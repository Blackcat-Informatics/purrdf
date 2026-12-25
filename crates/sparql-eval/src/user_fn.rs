// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Dynamic, host-injected user functions â of two kinds under one IRI namespace.
//!
//! A call-position IRI that is under no configured extension-function namespace
//! (so not the closed, parse-time-resolved `PurrdfFn` set) is lowered by the
//! parser to [`Function::Custom`](purrdf_sparql_algebra::Function::Custom) and
//! resolved at eval time against a caller-injected [`UserFunctionRegistry`] â the
//! open counterpart to `PurrdfFn` dispatch. The registry holds two independent
//! kinds keyed by IRI, hard-failing on a cross-kind collision so an IRI is
//! unambiguously one kind or the other:
//!
//! - **SHACL-AF SPARQL-bodied** ([`UserFunction`]) â declared by a shapes graph as
//!   an IRI typed `sh:SPARQLFunction` with ordered `sh:parameter`s, an optional
//!   `sh:returnType`, and a `sh:select`/`sh:ask` body. This kind is pure data
//!   (parsed body + parameter metadata); executing a call binds the arguments to
//!   the parameter variables as a pre-binding rewrite (the same `crate::substitute`
//!   path `$this` injection uses) and evaluates the body in a recursion-bounded
//!   child context, keeping SPARQL execution inside the evaluator and the registry
//!   free of engine coupling.
//!
//! - **Native (host-Rust closure)** ([`NativeFunction`], registered via
//!   [`UserFunctionRegistry::register_native`]) â a `Send + Sync` closure over the
//!   already-evaluated argument values (see [`NativeFnBody`]) for scoring
//!   predicates whose bodies cannot be expressed in SPARQL (e.g. an external-index
//!   read). It carries a declared [`Arity`] (fail-fast checked before the closure
//!   runs) and a [`Volatility`] the fork-join parallel-evaluation gate consults to
//!   decide whether the call may run across worker threads. It takes no
//!   [`EvalCtx`] and so cannot re-enter the evaluator.
//!
//! - **Dataset-aware (expression-bodied)** ([`ExprFunction`], registered via
//!   [`UserFunctionRegistry::register_expr`]) â a `Send + Sync` closure that, unlike
//!   the native kind, is handed the GRAPH the calling query is running over plus the
//!   current call depth, through [`ExprFnCall`]. It exists for the SHACL 1.2 SPARQL
//!   Extensions Â§7 "Declaring SPARQL Functions based on Node Expressions" seam, where
//!   the body is a node expression evaluated against a focus graph rather than a
//!   SPARQL query. See [`ExprFnCall::focus_graph`] for why the graph is a concrete
//!   [`Arc<RdfDataset>`] rather than the context's own `D: DatasetView` (which is not
//!   object-safe â it carries an associated `Id` type), and `eval_expr_function` for
//!   the re-entrancy bound.
//!
//! # One error channel across all three kinds
//!
//! Every kind reports "this call has no value for this solution" the same way:
//! `Ok(None)`, the SPARQL expression error of Â§17.2. `Err` is reserved for a hard
//! failure that aborts the whole query. That uniformity is load-bearing rather than
//! tidy â a seam without the `Ok(None)` exit forces a per-solution domain refusal
//! (a malformed literal, an out-of-range index, a type mismatch) onto `Err`, which
//! aborts a query the specification says should merely drop a row or leave a
//! variable unbound. See [`NativeFnBody`] for the specification text and for why
//! the enclosing operator, not the body, decides which of those two outcomes a
//! given `Ok(None)` produces.

use purrdf_hash::Domain;
use purrdf_hash::sha2::Sha256;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

use purrdf_core::{ContentDigest, DatasetView, RdfDataset, TermValue};

use crate::DetHashMap;
use crate::error::EvalError;
use crate::error::{NativeDiagnostic, NativeDiagnosticKind};
#[cfg(test)]
use crate::eval::evaluate_query_evaluated;
use crate::eval::{EvalCtx, EvaluatedOutcome, Outcome, materialize_solutions};
use crate::registry_id::{RegistryId, digest_framed_part as append_framed_part};
use crate::witness::RelationWitness;
use crate::workspace::{AdmittedVec, WorkspaceCapability, WorkspaceTerm};

/// The result form of a function body: a `sh:select` returns the projected value of
/// its one solution (a second solution is an error); a `sh:ask` returns an
/// `xsd:boolean`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserFnBody {
    /// A `sh:select` body: the return value is the projected variable of the one
    /// solution row (an empty result is no value; a second row is an error).
    Select,
    /// A `sh:ask` body: the return value is the `xsd:boolean` of the ASK.
    Ask,
}

/// The `sh:nodeKind` of a parameter or return value, when constrained.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeKind {
    /// `sh:IRI`.
    Iri,
    /// `sh:BlankNode`.
    BlankNode,
    /// `sh:Literal`.
    Literal,
    /// `sh:BlankNodeOrIRI`.
    BlankNodeOrIri,
    /// `sh:BlankNodeOrLiteral`.
    BlankNodeOrLiteral,
    /// `sh:IRIOrLiteral`.
    IriOrLiteral,
}

/// The optional `sh:datatype`/`sh:nodeKind` type constraint on a parameter or the
/// return value. An empty constraint (`None`/`None`) accepts any term.
#[derive(Debug, Clone, Default)]
pub struct TypeConstraint {
    /// The required literal datatype IRI (`sh:datatype`), if any.
    pub datatype: Option<String>,
    /// The required node kind (`sh:nodeKind`), if any.
    pub node_kind: Option<NodeKind>,
}

impl TypeConstraint {
    /// Whether this constraint imposes any requirement.
    fn is_any(&self) -> bool {
        self.datatype.is_none() && self.node_kind.is_none()
    }

    /// Validate `value` against this constraint. `role` names the position
    /// (`parameter ?var` / `return value`) for the error message.
    fn check(&self, iri: &str, role: &str, value: &TermValue) -> Result<(), EvalError> {
        if self.is_any() {
            return Ok(());
        }
        if let Some(nk) = self.node_kind
            && !matches_node_kind(value, nk)
        {
            return Err(EvalError::function(format!(
                "SHACL-AF function <{iri}> {role} violates its sh:nodeKind constraint"
            )));
        }
        if let Some(dt) = &self.datatype {
            let ok = matches!(value, TermValue::Literal { datatype, .. } if datatype == dt);
            if !ok {
                return Err(EvalError::function(format!(
                    "SHACL-AF function <{iri}> {role} is not a literal of datatype <{dt}>"
                )));
            }
        }
        Ok(())
    }
}

/// A parameter of a [`UserFunction`]: the pre-bound variable name plus its type
/// constraint. Parameters are stored in call order (ascending `sh:order`, IRI as a
/// deterministic tiebreak).
#[derive(Debug, Clone)]
pub struct UserFnParam {
    /// The pre-bound SPARQL variable name (the local name of the parameter's
    /// `sh:path`/`sh:predicate` predicate).
    pub var: String,
    /// The parameter's `sh:datatype`/`sh:nodeKind` constraint.
    pub constraint: TypeConstraint,
}

/// A declared SHACL-AF SPARQL-based function: its ordered parameters, the count of
/// leading required (non-`sh:optional`) parameters, the body's **text**, and the
/// return-value constraint.
///
/// # Why the body is text and not algebra
///
/// A body is SPARQL like any other SPARQL, so whether a predicate IRI inside it is a
/// data edge or a call to a registered relation is decided by the
/// [`ExtensionEnv`](crate::extension_env::ExtensionEnv) in force â not by the text,
/// and not by whoever happened to parse it first.
///
/// This field held an `Arc<Query>` and that was the defect. A declaration is read
/// once, at shapes-load time, while the relation registry is a call-scoped table
/// installed per validation; a body frozen to algebra at load time was therefore
/// frozen under whatever options the loader had, which was none. A registered
/// relation IRI in a body lowered to an ordinary triple pattern, matched the base
/// graph, found nothing, and the validation reported conformance â with no
/// diagnostic, because a bare IRI in predicate position is a perfectly legal triple
/// pattern and nothing at parse time could know otherwise.
///
/// Keeping the text is what makes the body bindable later, and binding it later is
/// the only correct time: the same declaration may be validated many times under
/// different environments, so there is no single parse that is right for all of
/// them. [`BoundFunctionRegistry`] is a registry whose every body has been bound to
/// one environment, and it is the only form the evaluator accepts.
#[derive(Debug, Clone)]
pub struct UserFunction {
    /// The parameters in call order.
    pub params: Vec<UserFnParam>,
    /// The number of leading required parameters (arity is `[required, params.len()]`).
    pub required: usize,
    /// The `sh:select`/`sh:ask` body's SPARQL text, prefix header included, exactly
    /// as the declaration spelled it. See the type's docs for why this is text.
    pub body: Arc<str>,
    /// Whether the body is a SELECT or an ASK.
    pub kind: UserFnBody,
    /// The `sh:returnType` constraint on the produced value, if declared.
    pub return_constraint: TypeConstraint,
}

/// A typed refusal of a SPARQL-bodied function's actual invocation.
///
/// The original error remains available through [`Self::cause`] across nested
/// function calls and parallel worker reduction. Clones share its identity;
/// equality compares that identity rather than its rendered message.
#[derive(Clone)]
pub struct UserFunctionRefusal {
    cause: Arc<dyn purrdf_hash::error::NativeError>,
    observer: Option<Arc<dyn UserFunctionAdmission>>,
}

impl UserFunctionRefusal {
    /// Retain an exact caller-owned cause. This allocates only on refusal.
    pub fn new(cause: impl purrdf_hash::error::NativeError + 'static) -> Self {
        Self {
            cause: Arc::new(cause),
            observer: None,
        }
    }

    /// The original typed cause, including its downcast identity.
    #[must_use]
    pub fn cause(&self) -> &(dyn std::error::Error + Send + Sync + 'static) {
        self.cause.as_ref()
    }

    fn with_observer(mut self, observer: &Arc<dyn UserFunctionAdmission>) -> Self {
        self.observer = Some(Arc::clone(observer));
        self
    }

    /// Retain the selected cause before diagnostic conversion discards its type.
    /// An engine request decorates this observer until its final source checkpoint
    /// has decided whether the query error is authoritative.
    pub(crate) fn observe(&self) {
        if let Some(observer) = &self.observer {
            observer.observe_refusal(self);
        }
    }
}

purrdf_hash::debug_non_exhaustive!(UserFunctionRefusal { cause });

impl purrdf_hash::error::StructuredError for UserFunctionRefusal {
    purrdf_hash::error_visit! {
        @record self { cause, observer } => "sparql-user-function-refusal" {
            "cause" => Cause(&*self.cause),
        }
    }
}

impl PartialEq for UserFunctionRefusal {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.cause, &other.cause)
    }
}

impl Eq for UserFunctionRefusal {}

impl core::fmt::Display for UserFunctionRefusal {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        core::fmt::Display::fmt(&self.cause, f)
    }
}

impl std::error::Error for UserFunctionRefusal {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.cause())
    }
}

/// A caller-selected law for actual SPARQL-bodied function invocations.
///
/// Admission sees the original prepared query and every declared parameter,
/// including optional parameters omitted on this call. It runs after argument
/// validation and the invocation's governor charge, before substitution or body
/// evaluation. A mandatory unbound argument or a short-circuited expression does
/// not invoke it. Implementations must make admission deterministic and safe for
/// concurrent calls; retain diagnostic evidence in [`Self::observe_refusal`],
/// which receives only the authoritative query error after the engine's final
/// source checkpoint. Operational source failures and suppressed errors are not
/// observed.
///
/// Ordinary requests install no law and perform no callback or allocation.
pub trait UserFunctionAdmission: Send + Sync {
    /// Admit this original query under the function's declared parameter set.
    ///
    /// # Errors
    ///
    /// Return the exact typed cause when the selected law refuses invocation.
    fn admit(
        &self,
        function: &UserFunction,
        query: &purrdf_sparql_algebra::Query,
    ) -> Result<(), UserFunctionRefusal>;

    /// Recover the exact cause selected for the returned engine diagnostic after
    /// its final source checkpoint. Worker-local refusals that lose to an earlier
    /// error, and query refusals replaced by an operational failure, are not observed.
    fn observe_refusal(&self, refusal: &UserFunctionRefusal);
}

/// Request-local publication of an admission cause after storage precedence is
/// settled. The empty path allocates nothing; selected requests lazily allocate
/// one decorator after their configured context passes workspace admission.
#[derive(Default)]
pub(crate) struct RefusalPublication {
    admission: std::sync::OnceLock<DeferredAdmission>,
}

type DeferredAdmission = (
    Arc<dyn UserFunctionAdmission>,
    Arc<DeferredFunctionAdmission>,
);

impl RefusalPublication {
    pub(crate) fn admission(
        &self,
        owner: &Arc<dyn UserFunctionAdmission>,
    ) -> &Arc<dyn UserFunctionAdmission> {
        &self
            .admission
            .get_or_init(|| {
                let deferred = Arc::new(DeferredFunctionAdmission {
                    owner: Arc::clone(owner),
                    refusal: std::sync::Mutex::new(None),
                });
                (deferred.clone(), deferred)
            })
            .0
    }

    /// Publish only a returned query error. A discarded pending capsule has no
    /// observer owner, so it cannot retain its decorator in an Arc cycle.
    pub(crate) fn finish<T, E>(
        &self,
        result: Result<T, E>,
        is_query_error: impl FnOnce(&E) -> bool,
    ) -> Result<T, E> {
        if let Some((_, admission)) = self.admission.get() {
            let refusal = admission
                .refusal
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            if result.as_ref().is_err_and(is_query_error)
                && let Some(refusal) = refusal
            {
                admission.owner.observe_refusal(&refusal);
            }
        }
        result
    }
}

struct DeferredFunctionAdmission {
    owner: Arc<dyn UserFunctionAdmission>,
    refusal: std::sync::Mutex<Option<UserFunctionRefusal>>,
}

impl UserFunctionAdmission for DeferredFunctionAdmission {
    fn admit(
        &self,
        function: &UserFunction,
        query: &purrdf_sparql_algebra::Query,
    ) -> Result<(), UserFunctionRefusal> {
        self.owner.admit(function, query)
    }

    fn observe_refusal(&self, refusal: &UserFunctionRefusal) {
        *self
            .refusal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(UserFunctionRefusal {
            cause: Arc::clone(&refusal.cause),
            observer: None,
        });
    }
}

/// A native (host-Rust) user function body: a closure over the already-evaluated,
/// dataset-independent argument values.
///
/// # The three exits, and why there are three
///
/// A body returns one of exactly three things, and picking the wrong one is a
/// specification violation rather than a matter of taste:
///
/// * `Ok(Some(value))` â the function's value for this call.
/// * `Ok(None)` â a SPARQL **expression error**: the arguments are the wrong type,
///   or the operation is undefined on them, so *this call* has no value. It is
///   scoped to the one solution being evaluated. SPARQL 1.1 Â§17.2 puts extension
///   functions squarely in this channel â "Functions invoked with an argument of
///   the wrong type will produce a type error" â and the enclosing operator then
///   decides the outcome: a `FILTER` **drops that solution** (Â§17 "FILTERs
///   eliminate any solutions that, when substituted into the expression, either
///   result in an effective boolean value of false or produce an error"), while a
///   `BIND`/`SELECT`-expression **leaves the variable unbound** (Â§10 "If the
///   evaluation of the expression produces an error, the variable remains unbound
///   for that solution but the query evaluation continues"; algebra Â§18.5
///   `Extend(Î¼, var, expr) = Î¼ if var not in dom(Î¼) and expr(Î¼) is an error`).
///   Those are two different outcomes from one signal, and the evaluator â not the
///   host closure â is what knows which context the call sits in.
/// * `Err(_)` â a **hard failure that aborts the whole query**, for a condition no
///   per-solution outcome can honestly express: the host's wiring is unusable, or
///   the function is registered but not implemented. `Ok(None)` there would be a
///   silent wrong answer, because a dropped row and an unbound variable are
///   indistinguishable from an honest empty result.
///
/// This is the same channel [`ExprFnBody`] carries, deliberately spelled the same
/// way: the two seams differ in what the evaluator *hands* a body (see
/// [`ExprFnCall`]), never in how a body reports that it has no value. A seam with
/// no `Ok(None)` exit forces every domain refusal onto `Err`, which turns one bad
/// literal in one row into a failed query â so there is no lossy variant of this
/// type to pick by accident.
///
/// The arguments arrive as a slice of **borrows** (`&[&TermValue]`): every value
/// already lives in the evaluator's per-call argument buffer for the duration of
/// the call, so the dispatch path lends the closure those borrows rather than deep
/// cloning each [`TermValue`] (which owns heap strings for IRIs/literals) on the
/// per-row scoring hot path this seam exists to serve. A closure that needs to
/// retain a value past the call clones it itself.
///
/// Unlike a [`UserFunction`]'s SPARQL body, this takes **no [`EvalCtx`]** â it
/// therefore cannot re-enter the evaluator, so there is no recursion/re-entrancy
/// boundary to bound (the SPARQL-bodied path's logical depth policy does not
/// apply here). When a function is declared non-[`Volatile`](Volatility::Volatile)
/// it **must** be deterministic within a query: the fork-join parallel-evaluation
/// gate relies on that declaration alone to decide whether the call may run across
/// worker threads, so a closure that lies about its own volatility can silently
/// diverge under parallel evaluation.
pub type NativeFnBody =
    Arc<dyn Fn(&[&TermValue]) -> Result<Option<TermValue>, EvalError> + Send + Sync>;

/// A native producer sharing the invocation's physical admission capability.
///
/// The body admits every temporary before allocating it and returns its original
/// output owner. An operational refusal must stop production immediately.
pub type AdmittedNativeFnBody = Arc<
    dyn Fn(&[&TermValue], &WorkspaceCapability) -> Result<Option<WorkspaceTerm>, EvalError>
        + Send
        + Sync,
>;

/// An admitted native body with internal work and cancellation checkpoints.
/// The result keeps its original physical allocation, including across clones.
pub type MeteredNativeFnBody =
    Arc<dyn Fn(&NativeFnCall<'_>) -> Result<Option<WorkspaceTerm>, EvalError> + Send + Sync>;

/// Arguments and immutable capabilities of one native function invocation.
#[derive(Debug)]
#[non_exhaustive]
pub struct NativeFnCall<'a> {
    /// The actual call-position IRI.
    pub iri: &'a str,
    /// Values borrowed from the evaluator's original argument owners.
    pub args: &'a [&'a TermValue],
    /// Work charging and stop checks, with no evaluator or dataset access.
    pub context: &'a NativeFnContext<'a>,
    /// Actual physical admission shared with the invoking query.
    pub workspace: &'a WorkspaceCapability,
    /// Caller-selected immutable geographic bindings and numerical policy.
    pub geo: &'a purrdf_geo_kernel::GeoProfile,
}

#[derive(Clone, Copy)]
enum NativeCharge {
    Work(u64),
    WorkspaceGrowth(u64),
    Checkpoint,
}

/// A borrowed native body's restricted work and cancellation capability.
/// Numerical code releases its floating environment guard before invoking it.
pub struct NativeFnContext<'a> {
    charge: &'a dyn Fn(NativeCharge) -> Result<(), purrdf_core::TrippedGovernor>,
    stopped: core::cell::Cell<Option<purrdf_core::TrippedGovernor>>,
    workspace: &'a WorkspaceCapability,
    physical_failure: core::cell::RefCell<Option<EvalError>>,
}
purrdf_hash::debug_non_exhaustive!(NativeFnContext<'_> { stopped });

impl NativeFnContext<'_> {
    /// Borrow the actual query's physical admission capability.
    #[must_use]
    pub const fn workspace(&self) -> &WorkspaceCapability {
        self.workspace
    }

    /// Whether this invocation has already recorded its original governor stop.
    pub(crate) fn has_stopped(&self) -> bool {
        self.stopped.get().is_some()
    }

    /// Preserve the first actual physical failure without rendering a second
    /// diagnostic or replacing the governor's original stop cause.
    pub(crate) fn record_physical_failure(&self, error: EvalError) {
        let mut failure = self.physical_failure.borrow_mut();
        if failure.is_none() {
            *failure = Some(error);
        }
    }

    /// Charge the operation law's documented units before the next work chunk.
    /// # Errors
    /// Returns the first governor that refused work or stopped this invocation.
    pub fn charge_work(&self, units: u64) -> Result<(), purrdf_core::TrippedGovernor> {
        self.apply(NativeCharge::Work(units))
    }
    /// Report additional numerical-policy workspace to the scratch governor.
    /// Physical ownership must also use [`NativeFnCall::workspace`] before birth.
    /// # Errors
    /// Returns the original refusing governor; this never acquires a physical grant.
    pub fn charge_workspace_growth(&self, bytes: u64) -> Result<(), purrdf_core::TrippedGovernor> {
        self.apply(NativeCharge::WorkspaceGrowth(bytes))
    }
    /// Poll the selected host stop law without consuming fuel.
    /// # Errors
    /// Returns the governor that stopped the call.
    pub fn checkpoint(&self) -> Result<(), purrdf_core::TrippedGovernor> {
        self.apply(NativeCharge::Checkpoint)
    }
    fn apply(&self, charge: NativeCharge) -> Result<(), purrdf_core::TrippedGovernor> {
        if let Some(stopped) = self.stopped.get() {
            return Err(stopped);
        }
        let result = (self.charge)(charge);
        if let Err(stopped) = result {
            self.stopped.set(Some(stopped));
        }
        result
    }
}

pub(crate) fn metered_native_call<D: DatasetView + Sync, T>(
    ctx: &EvalCtx<'_, D>,
    work_point: crate::governor::ChargePoint,
    body: impl FnOnce(&NativeFnContext<'_>) -> T,
) -> (T, Option<purrdf_core::TrippedGovernor>, Option<EvalError>) {
    let charge = |point| match point {
        NativeCharge::Work(units) => ctx.charge_occurrences(work_point, units),
        NativeCharge::WorkspaceGrowth(bytes) => {
            if let Some(stopped) = ctx.stop_check() {
                return Err(stopped);
            }
            ctx.charge_amount(purrdf_core::ResourceDimension::ScratchBytes, bytes)
        }
        NativeCharge::Checkpoint => ctx.stop_check().map_or(Ok(()), Err),
    };
    native_call(&ctx.growth, &charge, body)
}

fn native_call<T>(
    workspace: &WorkspaceCapability,
    charge: &dyn Fn(NativeCharge) -> Result<(), purrdf_core::TrippedGovernor>,
    body: impl FnOnce(&NativeFnContext<'_>) -> T,
) -> (T, Option<purrdf_core::TrippedGovernor>, Option<EvalError>) {
    let context = NativeFnContext {
        charge,
        stopped: core::cell::Cell::new(None),
        workspace,
        physical_failure: core::cell::RefCell::new(None),
    };
    let result = body(&context);
    let failure = context.physical_failure.into_inner();
    (result, context.stopped.get(), failure)
}

pub(crate) fn unmetered_native_call<T>(
    workspace: &WorkspaceCapability,
    body: impl FnOnce(&NativeFnContext<'_>) -> Result<T, EvalError>,
) -> Result<T, EvalError> {
    let (result, _, failure) = native_call(workspace, &|_| Ok(()), body);
    if let Some(error) = failure {
        drop(result);
        Err(error)
    } else {
        result
    }
}

#[derive(Clone)]
enum NativeBody {
    Resident(NativeFnBody),
    Admitted(AdmittedNativeFnBody),
    Metered(MeteredNativeFnBody),
    Standard(crate::geo::functions::GeofFunction),
    TemporalOrder(crate::TemporalOrderPredicate),
}

/// Everything a dataset-aware (expression-bodied) user function is given when it is
/// called: the IRI it was called through, the already-evaluated arguments, the graph
/// the calling query is running over, and the current user-function call depth.
///
/// [`ExprFnBody`] receives the query context its dataset-aware computation needs.
/// A native closure sees only values and therefore cannot read a graph or re-enter
/// an evaluator; an expression-bodied one is defined by a SHACL node expression,
/// whose evaluation is a function OF a graph (`evalExpr(expr, focusGraph, focusNode,
/// scope)`), so the graph has to travel with the call. A bound registry may also
/// supply shared application request state through [`Self::invocation_context`].
#[non_exhaustive]
pub struct ExprFnCall<'a> {
    invocation_context: Option<&'a (dyn core::any::Any + Send + Sync)>,
    /// Where a body that re-enters the evaluator deposits what the relations it
    /// invoked attested — see [`ExprFnCall::record_relations`].
    ///
    /// Private, and written only through that method: a witness is evidence about
    /// this call, so a body may ADD to it and must not be able to read, replace or
    /// clear what another call recorded.
    relations: &'a core::cell::RefCell<RelationWitness>,
    /// The call-position IRI the function was reached through.
    pub iri: &'a str,
    /// The already-evaluated argument values in call order; a `None` cell is an
    /// unbound argument.
    pub args: &'a [Option<TermValue>],
    /// The graph the calling query is running over â the specification's
    /// `focusGraph`.
    ///
    /// A concrete `Arc<RdfDataset>` rather than the evaluation context's own
    /// `D: DatasetView`: `DatasetView` carries an associated `Id` type, so `&dyn
    /// DatasetView` is not a legal type and the generic view cannot be erased behind
    /// a trait object. The frozen dataset IS the erased handle â every backend that
    /// can supply a focus graph supplies exactly this, and one that cannot supplies
    /// none, in which case the call never reaches a body at all (see
    /// `eval_expr_function`).
    ///
    /// It is supplied per QUERY, through
    /// [`QueryOptions::focus_graph`](crate::QueryOptions::focus_graph), never captured
    /// once at registration time. That is what makes a function called during round
    /// *n* of a fixpoint read round *n*'s graph: the caller passes the graph it is
    /// actually querying, so a rebuilt graph is a rebuilt argument rather than a stale
    /// capture.
    pub focus_graph: &'a Arc<RdfDataset>,
    /// The user-function call depth this invocation sits at (1 for a call from the
    /// top-level query). A callee that re-enters SPARQL evaluation propagates this
    /// through [`QueryOptions::call_depth`](crate::QueryOptions::call_depth) so a
    /// cycle that leaves and re-enters the evaluator is still bounded.
    pub depth: u32,
}

purrdf_hash::debug_non_exhaustive!(ExprFnCall<'_> { iri, args, focus_graph, depth });

impl ExprFnCall<'_> {
    /// Borrow the caller's application context, when its bound registry supplied
    /// one of this type. Standalone queries supply no application context.
    #[must_use]
    pub fn invocation_context<T: core::any::Any + Send + Sync>(&self) -> Option<&T> {
        self.invocation_context
            .and_then(<dyn core::any::Any + Send + Sync>::downcast_ref)
    }
}

/// A dataset-aware (expression-bodied) user function body: a closure over the
/// evaluated argument values AND the calling query's focus graph (see
/// [`ExprFnCall`]).
///
/// `Ok(None)` is the SPARQL "expression error / no value" result, exactly as it is
/// for [`NativeFnBody`] â see that type's "three exits" section for the specification
/// text and for why the *enclosing operator*, not the body, decides whether that
/// becomes a dropped solution or an unbound variable. `Err` is a hard failure that
/// aborts the query. A body that cannot evaluate something MUST take one of those two
/// exits â never a value it did not compute.
///
/// The two body types differ ONLY in what they are handed ([`ExprFnCall`] adds the
/// focus graph, call depth and application invocation context; [`NativeFnBody`] sees values alone and carries a
/// [`Volatility`] the fork-join gate reads). Their failure channels are identical, so
/// neither is the "lossy" one and a host cannot pick the wrong seam and quietly lose
/// per-solution error semantics.
pub type ExprFnBody =
    Arc<dyn Fn(&ExprFnCall<'_>) -> Result<Option<TermValue>, EvalError> + Send + Sync>;

/// A dataset-aware producer using the same physical capability as its caller.
/// Temporary allocations and the returned term retain their original grants.
pub type AdmittedExprFnBody = Arc<
    dyn Fn(&ExprFnCall<'_>, &WorkspaceCapability) -> Result<Option<WorkspaceTerm>, EvalError>
        + Send
        + Sync,
>;

#[derive(Clone)]
enum ExprBody {
    Resident(ExprFnBody),
    Admitted(AdmittedExprFnBody),
}

impl ExprFnCall<'_> {
    /// Record what the relations this body invoked attested, so it reaches the
    /// CALLING query's receipt.
    ///
    /// A body is free to re-enter the evaluator — that is what distinguishes this
    /// seam from the native one, whose closure gets no context and cannot. But a
    /// nested run produces its OWN governed outcome, and everything that outcome
    /// learned about the relations behind it dies with it unless it is handed back
    /// here. A relation that really served this query and told nobody is
    /// indistinguishable from one that was never asked, which is the failure this
    /// workspace's witness channel exists to prevent — and the SPARQL-bodied door
    /// already closes it (`eval_user_function` merges its child's witness on both of
    /// its exits). This is the same channel for the door that re-enters through a
    /// fresh evaluation rather than through a child context.
    ///
    /// Additive, and order-free in the way a witness is: [`RelationWitness::merge`]
    /// is commutative and associative, so a body making several nested runs may call
    /// this once per run in any order. A body that never re-enters the evaluator
    /// never calls it and pays nothing for its existence.
    pub fn record_relations(&self, witness: RelationWitness) {
        self.relations.borrow_mut().merge(witness);
    }
}

/// A registered dataset-aware function: its closure body plus its declared arity.
///
/// There is deliberately no [`Volatility`] axis. An expression-bodied function reads
/// the focus graph and may re-enter a whole evaluator, so it is never a candidate for
/// the fork-join parallel gate (`crate::parallel` refuses it unconditionally) and a
/// declaration either way would be a distinction without a difference.
#[derive(Clone)]
pub struct ExprFunction {
    body: ExprBody,
    pub(crate) arity: Arity,
}

purrdf_hash::debug_non_exhaustive!(
    /// The closure body has no `Debug` impl, so only the declared arity is shown.
    ExprFunction { arity }
);

/// A native function's determinism class â the volatility axis of its descriptor
/// (after PostgreSQL's `provolatile`).
///
/// The fork-join parallel-evaluation gate is this enum's sole consumer:
/// [`Volatile`](Self::Volatile) pins the call to sequential evaluation;
/// [`Stable`](Self::Stable) (deterministic *within one query* â e.g. a frozen
/// external-index read, or pure math over its arguments) may run across workers.
/// There is deliberately no bool-typed "purity" flag: the three-way Postgres
/// vocabulary (`IMMUTABLE`/`STABLE`/`VOLATILE`) is honest about the difference
/// between "never changes" and "fixed for the lifetime of one query", and a
/// frozen-index read is the latter, not the former.
///
/// `#[non_exhaustive]`: a finer class (e.g. `Immutable`, for a future
/// const-folding pass) is addable without a breaking change â no dead variant is
/// carried now.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[non_exhaustive]
pub enum Volatility {
    /// Deterministic for the lifetime of one query (a frozen external-index read,
    /// or pure math over its arguments). Safe to run across fork-join workers.
    Stable,
    /// May observe or mutate state that changes between calls within the same
    /// query (a mutable external resource, wall-clock time, RNG). Pinned to
    /// sequential evaluation.
    Volatile,
}

impl Volatility {
    /// A stable diagnostic label for this determinism class â shared by the
    /// property-function registry fingerprint (`crate::property_fn_plan::registry_fingerprint`)
    /// and every receipt that renders a [`PfDescriptor`](crate::property_fn::PfDescriptor),
    /// so both name the same class in the same words.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Volatile => "volatile",
        }
    }
}

/// A native function's declared argument arity, checked before the closure is
/// ever invoked (fail-fast: a wrong-count call never hands the host closure a
/// short or long slice).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Arity {
    /// Exactly `n` arguments.
    Exact(usize),
    /// Between `min` and `max` arguments, inclusive.
    Range {
        /// The minimum accepted argument count, inclusive.
        min: usize,
        /// The maximum accepted argument count, inclusive.
        max: usize,
    },
    /// At least `n` arguments (no upper bound).
    AtLeast(usize),
}

impl purrdf_hash::error::StructuredError for Arity {
    purrdf_hash::error_visit! {
        Exact(count) => "function-arity-exact" { "count" => Unsigned(*count as u128) },
        Range { min, max } => "function-arity-range" {
            "minimum" => Unsigned(*min as u128), "maximum" => Unsigned(*max as u128),
        },
        AtLeast(minimum) => "function-arity-at-least" { "minimum" => Unsigned(*minimum as u128) },
    }
}

impl Arity {
    /// Whether `count` arguments satisfies this declared arity.
    ///
    /// `pub(crate)` rather than private: `crate::property_fn_plan`'s prepare-time
    /// walk checks a custom aggregate's supplied `AGG(<iri>, argsâ¦)` argument
    /// count against its registered [`CustomAggregate`](crate::agg_fn::CustomAggregate)'s
    /// declared [`Arity`] the same way this module checks a native function's.
    pub(crate) fn accepts(self, count: usize) -> bool {
        match self {
            Self::Exact(n) => count == n,
            Self::Range { min, max } => (min..=max).contains(&count),
            Self::AtLeast(n) => count >= n,
        }
    }

    /// A stable, machine-facing encoding of this arity â
    /// deliberately INDEPENDENT of [`Display for Arity`](#impl-Display-for-Arity)
    /// just below, which exists only for human-facing diagnostics and is free to
    /// change wording (pluralization, punctuation, phrasing) without that being a
    /// breaking change to anything.
    ///
    /// `crate::agg_fn::registry_fingerprint` folds this into a prepared plan's
    /// identity. A load-bearing `Display` impl would mean a purely cosmetic
    /// wording edit silently invalidates every previously-prepared plan's cache
    /// key (or worse, two DIFFERENT arities that happen to render the same
    /// diagnostic words would collide) â this encoding exists so that can never
    /// happen: it is a variant tag plus its numeric fields, with no wording to
    /// drift.
    pub(crate) fn stable_display(self) -> impl core::fmt::Display {
        struct Encoding(Arity);
        impl core::fmt::Display for Encoding {
            fn fmt(&self, out: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                match self.0 {
                    Arity::Exact(n) => write!(out, "exact:{n}"),
                    Arity::Range { min, max } => write!(out, "range:{min}:{max}"),
                    Arity::AtLeast(n) => write!(out, "atleast:{n}"),
                }
            }
        }
        Encoding(self)
    }
}

impl core::fmt::Display for Arity {
    /// Human-facing wording only â NOT part of any stable fingerprint or cache-key
    /// encoding. See `Arity::stable_display`, which
    /// `crate::agg_fn::registry_fingerprint` uses instead, for the encoding that
    /// IS load-bearing; this impl is free to change wording at any time.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Exact(n) => write!(f, "exactly {n}"),
            Self::Range { min, max } => write!(f, "{min}..={max}"),
            Self::AtLeast(n) => write!(f, "at least {n}"),
        }
    }
}

/// A registered native function: its closure body plus its declared arity and
/// volatility. See [`NativeFnBody`] for the determinism contract the closure
/// itself must uphold.
#[derive(Clone)]
pub struct NativeFunction {
    body: NativeBody,
    pub(crate) arity: Arity,
    pub(crate) volatility: Volatility,
}

macro_rules! standard_native_population {
    ($($index:literal),* $(,)?) => { [$(NativeFunction {
        body: NativeBody::Standard(crate::geo::functions::GeofFunction::ALL[$index]),
        arity: crate::geo::functions::GeofFunction::ALL[$index].arity(),
        volatility: Volatility::Stable,
    }),*] };
}
static STANDARD_NATIVE: [NativeFunction; crate::geo::functions::GeofFunction::COUNT] = standard_native_population!(
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25,
    26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49,
    50, 51, 52, 53, 54, 55, 56, 57, 58, 59, 60, 61, 62, 63, 64, 65, 66, 67,
);

fn standard_native(iri: &str) -> Option<&'static NativeFunction> {
    let local = iri.strip_prefix(purrdf_iri::vocab::ogc::geof::NS)?;
    crate::geo::functions::GeofFunction::ALL
        .iter()
        .position(|function| function.local_name() == local)
        .map(|index| &STANDARD_NATIVE[index])
}

/// A parser namespace cannot intercept an immutable standard scalar function.
pub(crate) fn validate_standard_parser(
    options: &purrdf_sparql_algebra::ParserOptions,
    workspace: &WorkspaceCapability,
) -> Result<(), EvalError> {
    let mut conflict: Option<&str> = None;
    for function in crate::geo::functions::GeofFunction::ALL {
        // A namespace may end within either the official prefix or local name;
        // compare the borrowed split spelling without constructing a String.
        for namespace in &options.extension_fn_namespaces {
            let prefix = purrdf_iri::vocab::ogc::geof::NS;
            let intercepts = prefix.starts_with(namespace)
                || namespace
                    .strip_prefix(prefix)
                    .is_some_and(|suffix| function.local_name().starts_with(suffix));
            if intercepts && conflict.is_none_or(|old| function.local_name() < old) {
                conflict = Some(function.local_name());
            }
        }
    }
    if let Some(local) = conflict {
        return Err(NativeDiagnostic::error(
            NativeDiagnosticKind::StandardFunctionConflict,
            format_args!(
                "extension parser namespace intercepts immutable standard function <{}{local}>",
                purrdf_iri::vocab::ogc::geof::NS
            ),
            workspace,
        ));
    }
    Ok(())
}

pub(crate) fn validate_standard_algebra_with_memory(
    pattern: &purrdf_sparql_algebra::GraphPattern,
    memory: &mut purrdf_lex::allocation::Memory<'_, crate::workspace::LexicalFrame>,
) -> Result<(), EvalError> {
    use purrdf_sparql_algebra::{Expression, Flow, Function, NodeRef, Visit};
    let mut conflict = None;
    purrdf_sparql_algebra::walk::walk_pre_post_with_memory(
        NodeRef::Pattern(pattern),
        |visit, node, _| -> Result<Flow, purrdf_lex::allocation::StorageError> {
            if visit == Visit::Enter
                && let NodeRef::Expr(Expression::FunctionCall(Function::Purrdf(call), _)) = node
                && standard_native(&call.iri).is_some()
            {
                conflict = Some(call.iri.as_str());
                return Ok(Flow::Stop);
            }
            Ok(Flow::Descend)
        },
        memory,
    )
    .map_err(|error| {
        memory
            .admission_mut()
            .storage_error(error, "standard scalar validation walk")
    })?;
    // The shared walk's temporary grant must cover the work-list until it dies.
    // Its owner callback is the lower Memory scope, not a post-traversal fee.
    if let Some(iri) = conflict {
        return Err(NativeDiagnostic::error(
            NativeDiagnosticKind::StandardFunctionConflict,
            format_args!(
                "closed function annotation intercepts immutable standard function <{iri}>"
            ),
            memory.admission_mut().workspace(),
        ));
    }
    Ok(())
}

purrdf_hash::debug_non_exhaustive!(
    /// The closure body has no `Debug` impl, so only the declared arity and
    /// volatility are shown (the same two fields the fork-join parallel gate and
    /// the native-dispatch path `eval_native_function` consult).
    NativeFunction { arity, volatility }
);

/// A caller-injected table of user functions, keyed by function IRI. Holds two
/// independent kinds under two separate tables â SHACL-AF SPARQL-bodied
/// ([`UserFunction`]) and native Rust-closure ([`NativeFunction`]) â sharing one
/// IRI namespace: [`Self::insert`]/[`Self::register_native`] hard-fail on a
/// cross-kind collision (see their docs) so an IRI is unambiguously one kind or
/// the other, never silently shadowed. Built once per shapes graph / host
/// configuration and borrowed into evaluation via
/// [`NativeSparqlEngine::query_with_options_view`](crate::NativeSparqlEngine::query_with_options_view)
/// (via `QueryOptions::functions`).
#[derive(Default, Clone)]
pub struct UserFunctionRegistry {
    fns: DetHashMap<String, UserFunction>,
    native: DetHashMap<String, NativeFunction>,
    exprs: DetHashMap<String, ExprFunction>,
}

impl core::fmt::Debug for UserFunctionRegistry {
    /// A [`NativeFunction`]/[`ExprFunction`] closure has no `Debug` impl, so this
    /// lists the three tables' key sets (sorted for deterministic output) rather
    /// than deriving.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let mut sparql_bodied: Vec<&str> = self.fns.keys().map(String::as_str).collect();
        sparql_bodied.sort_unstable();
        let mut native: Vec<&str> = self.native.keys().map(String::as_str).collect();
        native.sort_unstable();
        let mut exprs: Vec<&str> = self.exprs.keys().map(String::as_str).collect();
        exprs.sort_unstable();
        f.debug_struct("UserFunctionRegistry")
            .field("fns", &sparql_bodied)
            .field("native", &native)
            .field("exprs", &exprs)
            .finish()
    }
}

impl UserFunctionRegistry {
    /// Whether executable bodies include opaque host closures.
    pub(crate) fn has_opaque_bodies(&self) -> bool {
        !self.native.is_empty() || !self.exprs.is_empty()
    }

    /// The canonical empty registry â the non-optional "no scalar functions
    /// registered" value every registry-carrying seam
    /// ([`crate::engine::QueryOptions::functions`],
    /// [`crate::eval::EvalCtx::user_functions`](crate::eval::EvalCtx),
    /// `crate::parallel::SafetyRegistries::functions`) now uses in place of the
    /// old `Option::None` spelling. Unlike
    /// [`crate::agg_fn::AggregateRegistry::EMPTY`]/[`crate::property_fn::PropertyFunctionRegistry::EMPTY`],
    /// this type carries no `RegistryId` (`crate::registry_id::RegistryId`) â a
    /// SHACL-AF/native function registry is never checked for plan identity (see
    /// `crate::engine`'s note on why `QueryOptions::functions` is deliberately
    /// excluded from `check_plan_matches_relations`) â so there is no identity
    /// question for this constant to answer either way.
    pub const EMPTY: Self = Self {
        fns: DetHashMap::with_hasher(crate::DetHasher::new()),
        native: DetHashMap::with_hasher(crate::DetHasher::new()),
        exprs: DetHashMap::with_hasher(crate::DetHasher::new()),
    };

    /// Register `func` under its `iri`. A later registration of the same IRI
    /// replaces the earlier one.
    ///
    /// # Panics
    ///
    /// Panics if `iri` is already registered as a [`NativeFunction`] or an
    /// [`ExprFunction`] â one IRI cannot be two kinds at once (a host
    /// misconfiguration, caught at registration time rather than silently shadowing
    /// one kind with another). Re-registering the same IRI with another
    /// SPARQL-bodied function is unaffected ("last write wins").
    pub fn insert(&mut self, iri: impl Into<String>, func: UserFunction) {
        let iri = iri.into();
        assert!(
            !self.native.contains_key(&iri),
            "IRI <{iri}> is already registered as a native function; cannot also register it as a SPARQL-bodied function"
        );
        assert!(
            !self.exprs.contains_key(&iri),
            "IRI <{iri}> is already registered as an expression-bodied function; cannot also register it as a SPARQL-bodied function"
        );
        self.fns.insert(iri, func);
    }

    /// Register a dataset-aware (expression-bodied) function under `iri`, with its
    /// declared calling `arity`. A later registration of the same IRI as another
    /// expression-bodied function replaces the earlier one ("last write wins").
    ///
    /// This is the registration seam SHACL 1.2 SPARQL Extensions Â§7.3 "Evaluation of
    /// Custom SPARQL Functions" asks an engine to use: "SPARQL engines SHOULD
    /// register a function for any SHACL instance of `sh:ListParameterExpressionFunction`
    /// from any provided shapes graph."
    ///
    /// # Panics
    ///
    /// Panics if `iri` is already registered as a SPARQL-bodied [`UserFunction`] or
    /// a [`NativeFunction`] â see [`Self::insert`]'s panic doc for the rationale
    /// (symmetric guard).
    pub fn register_expr(&mut self, iri: impl Into<String>, arity: Arity, body: ExprFnBody) {
        self.register_expr_body(iri.into(), arity, ExprBody::Resident(body));
    }

    /// Register a dataset-aware producer with physical ownership of its output.
    ///
    /// # Panics
    /// Panics on a cross-kind IRI collision, as [`Self::register_expr`] does.
    pub fn register_expr_admitted(
        &mut self,
        iri: impl Into<String>,
        arity: Arity,
        body: AdmittedExprFnBody,
    ) {
        self.register_expr_body(iri.into(), arity, ExprBody::Admitted(body));
    }

    fn register_expr_body(&mut self, iri: String, arity: Arity, body: ExprBody) {
        assert!(
            !self.fns.contains_key(&iri),
            "IRI <{iri}> is already registered as a SPARQL-bodied function; cannot also register it as expression-bodied"
        );
        assert!(
            !self.native.contains_key(&iri),
            "IRI <{iri}> is already registered as a native function; cannot also register it as expression-bodied"
        );
        self.exprs.insert(iri, ExprFunction { body, arity });
    }

    /// Register a native (host-Rust closure) function under `iri`, with its
    /// declared calling `arity` and determinism `volatility`. A later
    /// registration of the same IRI as another native function replaces the
    /// earlier one ("last write wins").
    ///
    /// The body reports a per-solution refusal as `Ok(None)` and a query-fatal one
    /// as `Err` â the SAME channel [`Self::register_expr`]'s body carries, and the
    /// reason a domain error here drops a row or leaves a variable unbound instead
    /// of aborting the query. See [`NativeFnBody`] for the three exits and the
    /// specification text behind them; the choice between this seam and
    /// [`Self::register_expr`] is about what the body needs to be *handed* (values
    /// alone, plus a volatility declaration, versus the calling query's focus graph
    /// and call depth), never about how it reports failure.
    ///
    /// # Panics
    ///
    /// Panics if `iri` is already registered as a SPARQL-bodied [`UserFunction`] or
    /// an [`ExprFunction`] â see [`Self::insert`]'s panic doc for the rationale
    /// (symmetric guard).
    pub fn register_native(
        &mut self,
        iri: impl Into<String>,
        arity: Arity,
        volatility: Volatility,
        body: NativeFnBody,
    ) {
        self.register_native_body(iri.into(), arity, volatility, NativeBody::Resident(body));
    }

    /// Register a native producer that admits its allocations before production.
    ///
    /// # Panics
    /// Panics on a cross-kind IRI collision, as [`Self::register_native`] does.
    pub fn register_native_admitted(
        &mut self,
        iri: impl Into<String>,
        arity: Arity,
        volatility: Volatility,
        body: AdmittedNativeFnBody,
    ) {
        self.register_native_body(iri.into(), arity, volatility, NativeBody::Admitted(body));
    }

    /// Register a producer that admits its own allocations and meters native work.
    pub fn register_native_metered(
        &mut self,
        iri: impl Into<String>,
        arity: Arity,
        volatility: Volatility,
        body: MeteredNativeFnBody,
    ) {
        self.register_native_body(iri.into(), arity, volatility, NativeBody::Metered(body));
    }

    /// Register an order predicate under a caller-supplied IRI. An unsettled
    /// comparison has no boolean value and retains undetermined evidence in
    /// evidence-aware evaluation.
    ///
    /// # Panics
    /// Panics on a cross-kind IRI collision, as [`Self::register_native`] does.
    pub fn register_temporal_order(
        &mut self,
        iri: impl Into<String>,
        predicate: crate::TemporalOrderPredicate,
    ) {
        self.register_native_body(
            iri.into(),
            Arity::Exact(predicate.arity()),
            Volatility::Stable,
            NativeBody::TemporalOrder(predicate),
        );
    }

    pub(crate) fn register_standard_geo(
        &mut self,
        iri: String,
        function: crate::geo::functions::GeofFunction,
    ) {
        self.register_native_body(
            iri,
            function.arity(),
            Volatility::Stable,
            NativeBody::Standard(function),
        );
    }

    /// Reject any non-identical shadow of the immutable official scalar set.
    /// The minimum conflicting IRI makes the refusal independent of map order.
    pub(crate) fn validate_standard(
        &self,
        workspace: &WorkspaceCapability,
    ) -> Result<(), EvalError> {
        let nonnative = self
            .fns
            .keys()
            .chain(self.exprs.keys())
            .filter(|iri| standard_native(iri).is_some());
        let native = self.native.iter().filter_map(|(iri, native)| {
            let standard = standard_native(iri)?;
            let same_body = matches!((&native.body, &standard.body),
                (NativeBody::Standard(left), NativeBody::Standard(right)) if left == right);
            (!same_body
                || native.arity != standard.arity
                || native.volatility != standard.volatility)
                .then_some(iri)
        });
        if let Some(iri) = nonnative.chain(native).min() {
            return Err(NativeDiagnostic::error(
                NativeDiagnosticKind::StandardFunctionConflict,
                format_args!(
                    "caller registration conflicts with immutable standard function <{iri}>"
                ),
                workspace,
            ));
        }
        Ok(())
    }

    fn register_native_body(
        &mut self,
        iri: String,
        arity: Arity,
        volatility: Volatility,
        body: NativeBody,
    ) {
        assert!(
            !self.fns.contains_key(&iri),
            "IRI <{iri}> is already registered as a SPARQL-bodied function; cannot also register it as native"
        );
        assert!(
            !self.exprs.contains_key(&iri),
            "IRI <{iri}> is already registered as an expression-bodied function; cannot also register it as native"
        );
        self.native.insert(
            iri,
            NativeFunction {
                body,
                arity,
                volatility,
            },
        );
    }

    /// Resolve a call-position IRI to its declared SPARQL-bodied function, if any.
    #[must_use]
    pub fn resolve(&self, iri: &str) -> Option<&UserFunction> {
        self.fns.get(iri)
    }

    /// Remove the SPARQL-bodied function registered under `iri`, returning it.
    ///
    /// The seam SHACL 1.2 SPARQL Extensions §7.3's redefinition rule needs: "If a
    /// function with the same IRI is already registered, SHACL engines MUST ignore
    /// the attempt to redefine it unless the function was previously added as a
    /// custom SPARQL function." A custom SPARQL function is therefore the one kind
    /// an expression-bodied registration replaces, and the cross-kind guard on
    /// [`Self::register_expr`] requires it gone first. Native and expression-bodied
    /// entries have no removal: §7.3 keeps them.
    pub fn remove_sparql_bodied(&mut self, iri: &str) -> Option<UserFunction> {
        self.fns.remove(iri)
    }

    /// Resolve a call-position IRI to its declared native function, if any.
    #[must_use]
    pub fn resolve_native(&self, iri: &str) -> Option<&NativeFunction> {
        standard_native(iri).or_else(|| self.native.get(iri))
    }

    /// Resolve a call-position IRI to its declared dataset-aware
    /// (expression-bodied) function, if any.
    #[must_use]
    pub fn resolve_expr(&self, iri: &str) -> Option<&ExprFunction> {
        self.exprs.get(iri)
    }

    /// Adjust a resident registration only while it still names `original`'s
    /// physical body. Replaced or admitted producers retain their own signature.
    /// This lets a selected execution law adapt an owned declaration without
    /// replacing an override or changing the original registry's identity.
    pub fn set_expr_arity_if_same_body(
        &mut self,
        iri: &str,
        original: &ExprFnBody,
        arity: Arity,
    ) -> bool {
        let Some(function) = self.exprs.get_mut(iri) else {
            return false;
        };
        if matches!(&function.body, ExprBody::Resident(body) if Arc::ptr_eq(body, original)) {
            function.arity = arity;
            true
        } else {
            false
        }
    }

    /// Whether a registered expression-bodied function requires an owned focus graph.
    #[must_use]
    pub fn requires_focus_graph(&self) -> bool {
        !self.exprs.is_empty()
    }

    /// Whether the registry holds no functions of any kind (the common case: no
    /// `sh:SPARQLFunction` declared and nothing registered, so evaluation carries
    /// no registry at all).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.fns.is_empty() && self.native.is_empty() && self.exprs.is_empty()
    }

    /// The number of declared functions across all three kinds.
    #[must_use]
    pub fn len(&self) -> usize {
        self.fns.len() + self.native.len() + self.exprs.len()
    }

    /// The registered SPARQL-bodied functions, as `(iri, function)` pairs â what
    /// [`crate::engine::NativeSparqlEngine::bind_functions`] walks to prepare each
    /// body. Native and expression-bodied functions are not included: neither has
    /// a SPARQL body, so neither has anything to bind.
    pub(crate) fn sparql_bodied(&self) -> impl Iterator<Item = (&String, &UserFunction)> {
        self.fns.iter()
    }

    /// Every SPARQL-bodied function's IRI and body TEXT, for a caller that wants to
    /// know what a body says without evaluating it — a pre-flight report on which of
    /// its predicate IRIs an environment would make calls of.
    ///
    /// Sorted by IRI, so a report over it is a pure function of the registry's
    /// contents rather than of its insertion order.
    pub fn sparql_bodied_texts(&self) -> Vec<(String, Arc<str>)> {
        let mut out: Vec<(String, Arc<str>)> = self
            .fns
            .iter()
            .map(|(iri, func)| (iri.clone(), Arc::clone(&func.body)))
            .collect();
        out.sort_by(|left, right| left.0.cmp(&right.0));
        out
    }
}

/// A [`UserFunctionRegistry`] whose every SPARQL body has been parsed and
/// feasibility-ordered against one [`ExtensionEnv`](crate::extension_env::ExtensionEnv).
///
/// # Why this is a separate type rather than a flag
///
/// The evaluator accepts only this type. That is the whole mechanism: an unbound
/// registry cannot reach `eval_user_function` (the crate-internal evaluator) at
/// all, so there is no
/// missing-body arm to write, no "not bound yet" error to raise, and no runtime
/// check to forget. A state that cannot be represented cannot be mishandled, and
/// refusing it at runtime would have been the weaker structure â it would still
/// have compiled, still have type-checked, and still have been reachable from every
/// call site nobody remembered to update.
///
/// It also makes the compiler produce the list of call sites. Changing the type
/// [`crate::engine::QueryOptions::functions`] accepts turns "find every place a
/// function registry is installed" from a grep, which can be wrong, into a build
/// error, which cannot.
///
/// # What it binds, and what it leaves alone
///
/// Only the SPARQL-bodied table is bound. Native and expression-bodied functions
/// are Rust closures with no SPARQL body and nothing to parse, so they pass through
/// untouched â they are reachable through this type exactly as before.
#[derive(Clone)]
pub struct BoundFunctionRegistry {
    data: Option<Arc<BoundFunctionData>>,
    invocation_context: Option<InvocationContext>,
}

struct BoundFunctionData {
    /// The declarations: parameters, arity, return constraints, body text, and the
    /// native and expression tables verbatim.
    inner: UserFunctionRegistry,
    /// One prepared, feasibility-ordered body per SPARQL-bodied function.
    bodies: DetHashMap<String, Arc<crate::engine::PreparedQuery>>,
    /// The environment every body above was bound against â compared per call, and
    /// cheap to compare because it is one integer (see [`RegistryId`]).
    env: RegistryId,
}

#[derive(Clone)]
enum InvocationContext {
    Strong(Arc<dyn core::any::Any + Send + Sync>),
    Weak(std::sync::Weak<dyn core::any::Any + Send + Sync>),
}

impl InvocationContext {
    fn retain(&self) -> Result<Arc<dyn core::any::Any + Send + Sync>, EvalError> {
        match self {
            Self::Strong(context) => Ok(Arc::clone(context)),
            Self::Weak(context) => context.upgrade().ok_or_else(|| {
                EvalError::function("the expression function invocation context was released")
            }),
        }
    }
}

impl core::fmt::Debug for BoundFunctionRegistry {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        // The prepared bodies are listed by IRI (sorted, for deterministic output)
        // rather than by algebra: a `PreparedQuery` renders to pages of pattern tree
        // that tell a reader nothing about which functions are bound, which is the
        // question this impl exists to answer.
        let mut bound: Vec<&str> = self.data().bodies.keys().map(String::as_str).collect();
        bound.sort_unstable();
        f.debug_struct("BoundFunctionRegistry")
            .field("declarations", &self.data().inner)
            .field("bound_bodies", &bound)
            .field("env", &self.data().env)
            .field("invocation_context", &self.invocation_context.is_some())
            .finish_non_exhaustive()
    }
}

impl BoundFunctionRegistry {
    /// The canonical bound-but-empty registry: nothing declared, so nothing to
    /// bind, so it is trivially bound against every environment.
    ///
    /// This is the one "no functions" value, exactly as
    /// [`UserFunctionRegistry::EMPTY`] was before it â no `Option`, no
    /// absent-versus-present-but-empty pair. Its environment is
    /// [`RegistryId::EMPTY`], which every environment check treats as
    /// universally compatible, because a registry with no bodies cannot have bound
    /// any of them to the wrong environment.
    pub const EMPTY: Self = Self {
        invocation_context: None,
        data: None,
    };

    fn data(&self) -> &BoundFunctionData {
        static EMPTY: BoundFunctionData = BoundFunctionData {
            inner: UserFunctionRegistry::EMPTY,
            bodies: DetHashMap::with_hasher(crate::DetHasher::new()),
            env: RegistryId::EMPTY,
        };
        self.data.as_deref().unwrap_or(&EMPTY)
    }

    /// Assemble a bound registry from declarations and their prepared bodies â the
    /// tail of [`crate::engine::NativeSparqlEngine::bind_functions`], which is the
    /// only way to reach it.
    pub(crate) fn from_prepared(
        inner: UserFunctionRegistry,
        bodies: DetHashMap<String, Arc<crate::engine::PreparedQuery>>,
        env: RegistryId,
    ) -> Self {
        if inner.is_empty() && bodies.is_empty() {
            return Self::EMPTY;
        }
        Self {
            data: Some(Arc::new(BoundFunctionData { inner, bodies, env })),
            invocation_context: None,
        }
    }

    /// Build shared state for expression-function invocations in this request.
    /// The builder receives a registry for nested queries sharing these exact
    /// declarations and prepared bodies, with a weak link to the new context.
    /// Retaining that registry in the context therefore creates no ownership cycle.
    /// Cloning or moving the returned registry retains the complete request.
    /// Context is read at invocation time; each query still supplies its focus graph.
    #[must_use]
    pub fn with_invocation_context<T: core::any::Any + Send + Sync>(
        mut self,
        build: impl FnOnce(Self) -> T,
    ) -> Self {
        let context = Arc::new_cyclic(|context: &std::sync::Weak<T>| {
            let mut nested = self.clone();
            nested.invocation_context = Some(InvocationContext::Weak(context.clone()));
            build(nested)
        });
        self.invocation_context = Some(InvocationContext::Strong(context));
        self
    }

    /// Borrow the application context owned by this registry. Nested registries
    /// borrow their context weakly and expose it only during an invocation;
    /// they cannot be reused as independent request owners through this method.
    #[must_use]
    pub fn owned_invocation_context<T: core::any::Any + Send + Sync>(&self) -> Option<&T> {
        match &self.invocation_context {
            Some(InvocationContext::Strong(context)) => context.downcast_ref(),
            Some(InvocationContext::Weak(_)) | None => None,
        }
    }

    /// Resolve a call-position IRI to its declaration and its bound body.
    ///
    /// Both halves come back together because both are needed and neither is
    /// meaningful alone: the declaration supplies the parameters the arguments bind
    /// to, and the prepared body is what the call evaluates.
    #[must_use]
    pub fn resolve(
        &self,
        iri: &str,
    ) -> Option<(&UserFunction, &Arc<crate::engine::PreparedQuery>)> {
        let func = self.data().inner.resolve(iri)?;
        let body = self.data().bodies.get(iri)?;
        Some((func, body))
    }

    /// Resolve a call-position IRI to its declared native function, if any.
    #[must_use]
    pub fn resolve_native(&self, iri: &str) -> Option<&NativeFunction> {
        self.data().inner.resolve_native(iri)
    }

    pub(crate) fn may_emit_evidence(&self, iri: &str) -> bool {
        self.resolve(iri).is_some()
            || self
                .resolve_native(iri)
                .is_some_and(|function| matches!(function.body, NativeBody::TemporalOrder(_)))
    }

    /// Resolve a call-position IRI to its declared dataset-aware
    /// (expression-bodied) function, if any.
    #[must_use]
    pub fn resolve_expr(&self, iri: &str) -> Option<&ExprFunction> {
        self.data().inner.resolve_expr(iri)
    }

    /// Whether a registered expression-bodied function requires an owned focus graph.
    #[must_use]
    pub fn requires_focus_graph(&self) -> bool {
        self.data().inner.requires_focus_graph()
    }

    /// Whether the registry holds no functions of any kind.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.data().inner.is_empty()
    }

    /// The number of declared functions across all three kinds.
    #[must_use]
    pub fn len(&self) -> usize {
        self.data().inner.len()
    }

    /// The declarations this was bound from, for a caller that needs the
    /// unbound view (a content fingerprint, a product writer).
    #[must_use]
    pub fn declarations(&self) -> &UserFunctionRegistry {
        &self.data().inner
    }

    /// The identity of the environment every body here was bound against.
    ///
    /// [`RegistryId::EMPTY`] means "no bodies, compatible with anything" â see
    /// [`Self::EMPTY`].
    #[must_use]
    pub fn env_id(&self) -> RegistryId {
        self.data().env
    }

    /// Bind `registry` against the canonical empty environment, through the
    /// production path.
    ///
    /// Test-only, and deliberately routed through
    /// [`crate::engine::NativeSparqlEngine::bind_functions`] rather than
    /// [`Self::from_prepared`]: a fixture that hand-assembled a bound registry
    /// would prove the evaluator works on bodies the production loader can never
    /// produce. Binding against the empty environment is the right default for a
    /// fixture that names no relation — a fixture that DOES name one must bind
    /// against an environment that holds it, which is the whole point.
    #[cfg(test)]
    pub(crate) fn bound_for_test(registry: UserFunctionRegistry) -> Self {
        crate::engine::NativeSparqlEngine::new()
            .bind_functions(registry, crate::extension_env::ExtensionEnv::empty())
            .expect("fixture bodies parse and admit against the empty environment")
    }

    /// Whether this registry's bodies may be evaluated under `env`.
    ///
    /// A registry with no SPARQL bodies is compatible with every environment,
    /// because it bound nothing and so cannot have bound anything wrongly.
    /// Otherwise the environments must be the SAME INSTANCE, not merely equal in
    /// content: two environments can declare identically and still resolve the same
    /// IRI to different relation implementations, which is precisely the
    /// distinction [`RegistryId`] exists to draw.
    #[must_use]
    pub fn admits(&self, env: &crate::extension_env::ExtensionEnv<'_>) -> bool {
        self.data().bodies.is_empty() || self.data().env == env.id()
    }
}

// ---------------------------------------------------------------------------
// The content fingerprint, and the population it covers
// ---------------------------------------------------------------------------

/// Which of a [`UserFunctionRegistry`]'s two populations a
/// [`content_fingerprint`] covers.
///
/// The registry holds three maps, but only two POPULATIONS, and the split is not
/// the same split as the three kinds:
///
/// - **`fns`** (SPARQL-bodied, via [`UserFunctionRegistry::insert`]) is filled by the
///   SHACL shapes parser from every `sh:SPARQLFunction`/`sh:Function` node in the
///   shapes graph. Each entry is pure data â ordered parameters, required count,
///   parsed body, return constraint â read out of that graph. â [`Declared`](Self::Declared).
///
/// - **`exprs`** (expression-bodied, via [`UserFunctionRegistry::register_expr`])
///   holds `Arc<dyn Fn>` closures, and that is exactly why the split cannot be made
///   on "is the body a closure". The ONLY producer of these entries is the shapes
///   parser itself: it mints one closure per `sh:ListParameterExpressionFunction`
///   declared IN the shapes graph, capturing nothing but that parsed declaration
///   (SHACL 1.2 SPARQL Extensions Â§7.3 asks an engine to register exactly this
///   class). Their existence and their declared arity are functions of the graph's
///   content, so a consumer re-parsing the same graph rebuilds them with no host
///   cooperation whatsoever. â [`Declared`](Self::Declared).
///
/// - **`native`** (via [`UserFunctionRegistry::register_native`]) holds `Arc<dyn Fn>`
///   closures that no shapes graph can describe and no parser path ever writes â a
///   host hands them in directly (the geospatial function table is the motivating
///   caller). Nothing but host wiring can reproduce one.
///   â [`Injected`](Self::Injected).
///
/// # Why this is a structural partition and not a heuristic
///
/// The three maps are separate fields with disjoint insertion paths â `insert`,
/// `register_expr` and `register_native` each write exactly one of them and no other
/// code reaches their contents â and the cross-kind collision guards on all three
/// mean one IRI lives in exactly one map. So "which population is this entry in" is
/// read off the data structure, never inferred from the entry's shape.
///
/// # The failure this prevents
///
/// Over-refusal. A producer fingerprints a registry the shapes parser built, which
/// necessarily contains the parser's own `exprs` closures. If those were counted as
/// host-injected, the consumer's requirement check would demand that its host supply
/// entries the parser is about to create anyway, and a perfectly valid restore would
/// be refused â the mirror of a silent drop, and the harder of the two to notice,
/// because a refusal reads as correct strictness and every test still passes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FnPopulation {
    /// Entries derivable from a shapes graph's own content: the SPARQL-bodied
    /// functions and the parser-created expression-bodied functions. Rebuildable at
    /// restore by re-parsing that graph, with no host cooperation.
    Declared,
    /// Entries only a host can supply: the native (host-Rust closure) functions.
    /// Nothing in a shapes graph produces one, so a consumer that lacks them cannot
    /// obtain them by re-parsing anything.
    Injected,
}

impl FnPopulation {
    /// A stable, machine-facing label for this population â folded into the
    /// fingerprint so the two populations of one registry can never digest alike.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Declared => "declared",
            Self::Injected => "injected",
        }
    }
}

/// The domain separator every user-function content fingerprint opens with â see
/// `crate::property_fn_plan`'s constant of the same name for why each registry kind
/// needs its own.
const CONTENT_DOMAIN: Domain = Domain::new(b"purrdf-sparql-eval/user-function-registry");

/// A **content-only** fingerprint of one [`FnPopulation`] of `functions`: every
/// entry's IRI, kind, declared arity and declared type constraints, IRI-sorted,
/// digested as a [`ContentDigest`].
///
/// # Why this registry gets two digests where the others get one
///
/// [`UserFunctionRegistry`] carries no
/// `RegistryId` (`crate::registry_id::RegistryId`) at all â a function registry is
/// not part of a prepared plan's in-process identity â so unlike
/// `crate::property_fn_plan::content_fingerprint` and
/// `crate::agg_fn::content_fingerprint` this is not the instance-free twin of an
/// existing fingerprint. It exists for the other half of the same job: an artifact
/// that must name the host registries it requires, and have that requirement checked
/// in another process.
///
/// That job needs the populations kept APART. A restoring process re-parses the
/// shapes graph, which rebuilds every [`Declared`](FnPopulation::Declared) entry on
/// its own; what it cannot rebuild, and what the artifact must therefore state as a
/// requirement its host has to satisfy, is the
/// [`Injected`](FnPopulation::Injected) half. One digest over the merged registry
/// could serve neither side: it would be unreproducible for the consumer (it embeds
/// host natives the consumer has not wired yet, refusing a valid restore) and
/// unusable as a requirement statement (it cannot say WHICH entries the host owes).
/// See [`FnPopulation`] for which map lands in which population and why that
/// assignment is structural.
///
/// # What it binds, and what it deliberately does not
///
/// Declarations **and SPARQL body text**. The `Arc<dyn Fn>` body of an
/// expression-bodied or native function has no content to digest and is still not
/// folded; a SPARQL-bodied function's body now is.
///
/// It was not, while the body was stored as parsed algebra: the only stable byte
/// form available for algebra is the serializer's rendering, and making that
/// load-bearing would turn a cosmetic wording change in an unrelated module into a
/// silent invalidation of every persisted artifact (the trap
/// `Arity::stable_display` exists to avoid for `Display`). That objection was
/// sound, and it is answered rather than overruled: [`UserFunction::body`] is now
/// the declaration's own SPARQL **text**, which no serializer can reword.
///
/// Folding it closes a real hole. Two registries whose functions declared identical
/// parameters, arities and return types but carried DIFFERENT bodies digested
/// identically, so a persisted artifact bound to one would open against the other.
///
/// The text is canonical with respect to prefix order by construction: the shapes
/// parser builds a body's `PREFIX` header from a `BTreeMap`, so the same logical
/// prefix map always renders the same lines in the same order however the caller
/// assembled it. That matters because this digest is a prepared product's identity
/// row: an order-sensitive fold here would refuse a valid restore, which is the
/// mirror of the defect and just as silent.
///
/// What it still does not bind is the ENVIRONMENT a body was later bound against.
/// That is deliberate and load-bearing: a [`Declared`](FnPopulation::Declared) entry
/// must stay rebuildable at restore from the shapes graph alone, with no host
/// cooperation, and folding the host's relation-registry identity in here would make
/// a consumer's recomputed digest depend on wiring it has not installed yet —
/// refusing a valid restore for the second time. The environment is identified
/// separately, by the artifact that actually needs to state it as a requirement.
///
/// # Errors
///
/// Returns the original storage refusal if ordering the borrowed declarations or
/// rendering an arity cannot be admitted. Declaration bytes stream into SHA-256.
pub fn content_fingerprint(
    functions: &UserFunctionRegistry,
    part: FnPopulation,
) -> Result<ContentDigest, EvalError> {
    let capability = WorkspaceCapability::resident();
    let mut frame = crate::workspace::LexicalFrame::new(&capability);
    content_fingerprint_with_memory(
        functions,
        part,
        &mut purrdf_lex::allocation::Memory::new(&mut frame),
    )
}

/// Compute the same declaration identity through the original request account.
pub(crate) fn content_fingerprint_with_memory(
    functions: &UserFunctionRegistry,
    part: FnPopulation,
    memory: &mut purrdf_lex::allocation::Memory<'_, crate::workspace::LexicalFrame>,
) -> Result<ContentDigest, EvalError> {
    let capability = memory.admission_mut().workspace().clone();
    let mut bytes = Sha256::new();
    append_framed_part(&mut bytes, "domain", CONTENT_DOMAIN.as_bytes());
    append_framed_part(&mut bytes, "population", part.label().as_bytes());
    match part {
        FnPopulation::Declared => {
            for &(iri, func) in &iri_sorted(&functions.fns, &capability)? {
                append_framed_part(&mut bytes, "iri", iri.as_bytes());
                append_framed_part(&mut bytes, "kind", b"sparql-bodied");
                append_framed_part(
                    &mut bytes,
                    "required",
                    &(func.required as u64).to_be_bytes(),
                );
                append_framed_part(
                    &mut bytes,
                    "param-count",
                    &(func.params.len() as u64).to_be_bytes(),
                );
                for param in &func.params {
                    append_framed_part(&mut bytes, "param-var", param.var.as_bytes());
                    append_constraint(&mut bytes, "param", &param.constraint);
                }
                append_framed_part(
                    &mut bytes,
                    "body-form",
                    body_form_label(func.kind).as_bytes(),
                );
                // The body's own text. Two functions that declare identically but
                // compute differently must not share an identity; before the body
                // was text there was no stable byte form to say so with.
                append_framed_part(&mut bytes, "body", func.body.as_bytes());
                append_constraint(&mut bytes, "return", &func.return_constraint);
            }
            for &(iri, func) in &iri_sorted(&functions.exprs, &capability)? {
                append_framed_part(&mut bytes, "iri", iri.as_bytes());
                append_framed_part(&mut bytes, "kind", b"expression-bodied");
                append_arity(&mut bytes, func.arity, memory)?;
            }
        }
        FnPopulation::Injected => {
            for &(iri, func) in &iri_sorted(&functions.native, &capability)? {
                append_framed_part(&mut bytes, "iri", iri.as_bytes());
                append_framed_part(&mut bytes, "kind", b"native");
                append_arity(&mut bytes, func.arity, memory)?;
                append_framed_part(&mut bytes, "volatility", func.volatility.label().as_bytes());
            }
        }
    }
    Ok(ContentDigest::from_raw(bytes.finalize()))
}

fn append_arity(
    out: &mut Sha256,
    arity: Arity,
    memory: &mut purrdf_lex::allocation::Memory<'_, crate::workspace::LexicalFrame>,
) -> Result<(), EvalError> {
    let result = (|| {
        let text = memory.format(&arity.stable_display())?;
        append_framed_part(out, "arity", text.as_bytes());
        memory.release_string(text)
    })();
    result.map_err(|error| {
        memory
            .admission_mut()
            .storage_error(error, "function fingerprint arity")
    })
}

/// One registry map's entries in IRI order â the fingerprint reads this rather than
/// the map's iteration order, exactly as
/// [`PropertyFunctionRegistry::describe`](crate::property_fn::PropertyFunctionRegistry::describe)
/// does, so the digest is a function of the registry's contents and not of the order
/// a host happened to register them in.
fn iri_sorted<'a, V>(
    map: &'a DetHashMap<String, V>,
    workspace: &WorkspaceCapability,
) -> Result<AdmittedVec<(&'a str, &'a V)>, EvalError> {
    let mut out =
        AdmittedVec::from_iter_admitted(map.iter().map(|(k, v)| (k.as_str(), v)), workspace)?;
    out.sort_unstable_by(|left, right| left.0.cmp(right.0));
    Ok(out)
}

/// Fold a parameter's or return value's [`TypeConstraint`] in under `role`.
///
/// `role` is framed as a VALUE rather than spliced into the label so the two call
/// sites cannot produce overlapping label spellings, and every field is emitted
/// unconditionally (absent ones as a zero presence byte) so an absent constraint and
/// a present-but-empty one stay distinguishable.
fn append_constraint(out: &mut Sha256, role: &str, constraint: &TypeConstraint) {
    append_framed_part(out, "constraint-role", role.as_bytes());
    append_optional_part(
        out,
        "constraint-datatype",
        constraint.datatype.as_deref().map(str::as_bytes),
    );
    append_optional_part(
        out,
        "constraint-node-kind",
        constraint.node_kind.map(node_kind_label).map(str::as_bytes),
    );
}

/// Append an optional field: always a one-byte presence flag under `label`, then the
/// value under the same label when present. Emitting the flag unconditionally is what
/// keeps the framing injective across a field that may or may not be there.
fn append_optional_part(out: &mut Sha256, label: &str, value: Option<&[u8]>) {
    append_framed_part(out, label, &[u8::from(value.is_some())]);
    if let Some(value) = value {
        append_framed_part(out, label, value);
    }
}

/// A stable, machine-facing label for a `sh:nodeKind` constraint â deliberately
/// independent of [`Debug`], which is free to change wording.
const fn node_kind_label(kind: NodeKind) -> &'static str {
    match kind {
        NodeKind::Iri => "iri",
        NodeKind::BlankNode => "blank-node",
        NodeKind::Literal => "literal",
        NodeKind::BlankNodeOrIri => "blank-node-or-iri",
        NodeKind::BlankNodeOrLiteral => "blank-node-or-literal",
        NodeKind::IriOrLiteral => "iri-or-literal",
    }
}

/// A stable, machine-facing label for a function body's result form â same rationale
/// as [`node_kind_label`].
const fn body_form_label(kind: UserFnBody) -> &'static str {
    match kind {
        UserFnBody::Select => "select",
        UserFnBody::Ask => "ask",
    }
}

/// Whether `value`'s node kind satisfies `nk`.
fn matches_node_kind(value: &TermValue, nk: NodeKind) -> bool {
    let (is_iri, is_blank, is_literal) = match value {
        TermValue::Iri(_) => (true, false, false),
        TermValue::Blank { .. } => (false, true, false),
        TermValue::Literal { .. } => (false, false, true),
        // A triple term is none of the three simple kinds.
        TermValue::Triple { .. } => (false, false, false),
    };
    match nk {
        NodeKind::Iri => is_iri,
        NodeKind::BlankNode => is_blank,
        NodeKind::Literal => is_literal,
        NodeKind::BlankNodeOrIri => is_blank || is_iri,
        NodeKind::BlankNodeOrLiteral => is_blank || is_literal,
        NodeKind::IriOrLiteral => is_iri || is_literal,
    }
}

/// Execute a resolved SHACL-AF function call: arity- and type-check the arguments,
/// bind them to the parameter variables, evaluate the body in a recursion-bounded
/// child context, and extract the single return value (`Ok(None)` = no value).
///
/// `args` are the already-evaluated argument values in call order (a `None` cell is
/// an unbound argument, which leaves that parameter variable unbound). The result is
/// a dataset-independent [`TermValue`]; the caller interns it into the parent
/// context.
///
/// # Errors
///
/// [`EvalError::Function`] on an arity or type-constraint violation, and
/// [`EvalError::FunctionOperational`] on exceeding the user-function recursion bound
/// during an ungoverned execution; propagates body evaluation errors. During a
/// governed execution, fuel and depth exhaustion are recorded on the
/// expression truncation channel and return `Ok(None)` here so they cannot masquerade as a
/// function failure.
pub(crate) fn eval_user_function<'d, D: DatasetView + Sync>(
    func: &'d UserFunction,
    body: &crate::engine::PreparedQuery,
    iri: &str,
    args: &[Option<TermValue>],
    ctx: &mut EvalCtx<'d, D>,
) -> Result<Option<TermValue>, EvalError> {
    eval_user_function_evidence(func, body, iri, args, ctx, &mut None)
}

/// Return a body's original evidence beside its value from the same execution.
/// The caller owns the suspension slot; no context-global last-result is used.
pub(crate) fn eval_user_function_evidence<'d, D: DatasetView + Sync>(
    func: &'d UserFunction,
    body: &crate::engine::PreparedQuery,
    iri: &str,
    args: &[Option<TermValue>],
    ctx: &mut EvalCtx<'d, D>,
    evidence: &mut Option<crate::evidence_exec::RowEvidence>,
) -> Result<Option<TermValue>, EvalError> {
    *evidence = None;
    let Some(invocation) = prepare_user_function(func, body, iri, args, ctx)? else {
        return Ok(None);
    };
    let (value, record) = crate::eval::evaluate_user_invocation(invocation, iri, ctx)?;
    *evidence = record;
    Ok(value)
}

/// One actual invocation, ready to move into the query driver's admitted stack.
pub(crate) struct UserInvocation<'f, 'd, D: DatasetView + Sync> {
    pub(crate) child: EvalCtx<'d, D>,
    pub(crate) query: crate::workspace::NativeSharedWorkspace<crate::expr::AdmittedQuery>,
    func: &'f UserFunction,
}

/// Validate, charge and admit one invocation before any body instruction runs.
pub(crate) fn prepare_user_function<'f, 'd, D: DatasetView + Sync>(
    func: &'f UserFunction,
    body: &crate::engine::PreparedQuery,
    iri: &str,
    args: &[Option<TermValue>],
    ctx: &mut EvalCtx<'d, D>,
) -> Result<Option<UserInvocation<'f, 'd, D>>, EvalError> {
    if args.len() < func.required || args.len() > func.params.len() {
        return Err(EvalError::function(format!(
            "SHACL-AF function <{iri}> expects {}..={} argument(s), got {}",
            func.required,
            func.params.len(),
            args.len()
        )));
    }

    // Bind each supplied argument to its parameter variable, type-checking as we go.
    // A mandatory parameter with an unbound (`None`) argument yields no result node
    // (SHACL-AF Â§5.2/Â§9.5): the function is not evaluated at all. An unbound OPTIONAL
    // argument simply leaves that parameter variable unbound (pre-binding semantics).
    for (idx, (arg, param)) in args.iter().zip(&func.params).enumerate() {
        match arg {
            Some(value) => {
                param
                    .constraint
                    .check(iri, &format!("parameter ?{}", param.var), value)?;
            }
            None if idx < func.required => return Ok(None),
            None => {}
        }
    }

    let mut substitutions = AdmittedVec::with_capacity(args.len(), &ctx.growth)?;
    for (arg, param) in args.iter().zip(&func.params) {
        if let Some(value) = arg {
            substitutions.push((param.var.as_str(), value))?;
        }
    }

    // The `user-function-invocation` charge point. Charged once per invocation that
    // actually reaches a body â an arity or type-constraint refusal above evaluated
    // nothing, and charging for work that never happened would make the schedule a
    // description of the query text rather than of the execution. A function body's own
    // evaluation then charges through the shared state, so a query cannot evade its
    // ceiling by moving work into a function.
    if let Err(tripped) = ctx.charge(crate::governor::ChargePoint::UserFunctionInvocation) {
        ctx.record_barrier(tripped);
        return Ok(None);
    }

    if let Some(admission) = &ctx.user_function_admission {
        admission
            .admit(func, body.query())
            .map_err(|refusal| EvalError::FunctionAdmission(refusal.with_observer(admission)))?;
    }

    // The body is copied, rewritten and evaluated from here, wherever in the caller's
    // evaluation the call sits: see `crate::stack`.
    crate::stack::check("user-defined function call")?;
    // Recursion-bounded child context (guards mutually-recursive functions).
    let Some(mut child) = ctx.child_for_user_fn()? else {
        return Ok(None);
    };
    // Pure SELECT/ASK bodies have no blank allocation. The registry-aware effect
    // test includes nested SPARQL functions; only a body that can mint needs the
    // parent's concrete identity reservations in its fresh computed-term table.
    if !child.pattern_is_parallel_safe(crate::eval::query_pattern(body.query())) {
        child.scratch = ctx.scratch.fresh_for_user_function_admitted(&ctx.growth)?;
        // Lazy indexing grows the parent and the copy retains its own labels.
        // Each arena owns a separate watermark against the same request budget.
        if let Err(tripped) = ctx
            .charge_scratch_growth()
            .and_then(|()| child.charge_scratch_growth())
        {
            ctx.record_barrier(tripped);
            return Ok(None);
        }
    }
    // The body's algebra, as bound against the environment in force â already
    // parsed with the relation registry's exact IRIs in `property_fn_iris`, and
    // already feasibility-ordered against those relations' declared access modes.
    // Both of those were missing while this was a load-time parse: a relation call
    // was an ordinary triple pattern, and a body that needed reordering failed per
    // row rather than being ordered once.
    #[cfg(test)]
    crate::op_count::count_copied(purrdf_sparql_algebra::NodeRef::Pattern(
        crate::eval::query_pattern(body.query()),
    ));
    let mut frame = crate::workspace::LexicalFrame::new(&ctx.growth);
    let query = {
        let mut memory = purrdf_lex::allocation::Memory::new(&mut frame);
        let copied = body
            .query()
            .clone_with_memory(&mut memory)
            .map_err(|error| {
                memory
                    .admission_mut()
                    .storage_error(error, "function body AST")
            })?;
        crate::substitute::apply_shacl_prebinding_with_memory(
            copied,
            crate::substitute::Prebindings::Referenced(&substitutions),
            &mut memory,
        )
        .map_err(crate::substitute::GroundFailure::into_eval_error)?
    };
    let query = crate::workspace::NativeSharedWorkspace::new_admitted(
        crate::expr::AdmittedQuery {
            query,
            _frame: frame,
        },
        &ctx.growth,
    )?;
    Ok(Some(UserInvocation { child, query, func }))
}

/// Complete the same invocation once, preserving its original state and evidence.
pub(crate) fn finish_user_function<D: DatasetView + Sync>(
    invocation: UserInvocation<'_, '_, D>,
    evaluated: EvaluatedOutcome<D::Id>,
    iri: &str,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<(Option<TermValue>, Option<crate::evidence_exec::RowEvidence>), EvalError> {
    let UserInvocation {
        mut child,
        query: _query,
        func,
    } = invocation;
    let outcome = match evaluated {
        EvaluatedOutcome::Complete(outcome) => outcome,
        EvaluatedOutcome::Truncated { certificate, .. } => {
            // A function call is an expression position, so a truncated body makes the
            // call's value unknowable rather than merely partial: an `ASK` body over a
            // partial answer can report `false` where the truth is `true`, and a `SELECT`
            // body can report a different first row. The trip is recorded on the shared
            // expression barrier, which makes the operator that owns the calling
            // expression withhold every row it produced â the same treatment an `EXISTS`
            // gets, for the same reason.
            child.record_barrier(certificate.tripped());
            ctx.bnode_counter = child.bnode_counter;
            ctx.rng_state = child.rng_state;
            // The body's attestations survive the truncation for the same reason the
            // minted identity state does: a relation the body invoked really did serve
            // this query, and the caller's receipt is the only place that fact can land.
            ctx.absorb_worker_witnesses([core::mem::take(&mut child.witness)])?;
            return Ok((None, None));
        }
    };
    let body_evidence = function_body_evidence(&outcome, &child)?;

    let result: Option<TermValue> = match (func.kind, outcome) {
        (UserFnBody::Ask, Outcome::Boolean(value)) => Some(TermValue::boolean(value)),
        (UserFnBody::Select, Outcome::Solutions(seq)) => {
            let (variables, rows) = materialize_solutions(&seq, &child)?;
            // A SHACL-AF function SELECT body yields a single result variable; a
            // multi-projection body has no well-defined return value.
            if variables.len() != 1 {
                return Err(EvalError::function(format!(
                    "SHACL-AF function <{iri}> SELECT body must project exactly one variable, got {}",
                    variables.len()
                )));
            }
            // SHACL Advanced Features, "SPARQL-based Functions": "the function's return
            // value is the binding of the (single) result variable of the first solution
            // in the result set. Since all other bindings will be ignored, such SELECT
            // queries should only return at most one solution." PurRDF reads the should
            // as a must: a body that returns a second solution has no single value to
            // return, and taking the first would make the call's value depend on an
            // order the query never fixed, so the call is refused rather than answered.
            if rows.len() > 1 {
                return Err(EvalError::function(format!(
                    "SHACL-AF function <{iri}> SELECT body returned {} solutions; SHACL \
                     Advanced Features says \"such SELECT queries should only return at most \
                     one solution\", read as a must, so the call has no single value",
                    rows.len()
                )));
            }
            // The single projected value of the one solution row; an empty result set
            // is "no value".
            rows.into_iter()
                .next()
                .and_then(|row| row.into_iter().next().flatten())
        }
        // The declaration parser pairs `kind` with the matching body form, so a
        // mismatch is an internal invariant violation, not user input.
        (kind, outcome) => {
            return Err(EvalError::FunctionBodyOutcome {
                function: iri.to_owned(),
                body: match kind {
                    UserFnBody::Select => "Select",
                    UserFnBody::Ask => "Ask",
                },
                outcome: outcome.form_label(),
            });
        }
    };

    // Merge the child's minted identity / entropy / constructed state back into
    // the parent so it survives the return boundary: body-minted blanks stay
    // globally unique across calls, RAND()/UUID()/STRUUID() advance the stream
    // rather than replay it, and rdf:List quads constructed by listSlice/
    // listConcat remain reachable in the enclosing query's results.
    ctx.bnode_counter = child.bnode_counter;
    ctx.rng_state = child.rng_state;
    ctx.constructed
        .append_admitted(&mut child.constructed, &ctx.growth)?;
    // And the body's relation attestations: a SHACL-AF function body is SPARQL like any
    // other and may invoke a registered relation, so what that relation attested belongs
    // on the CALLING query's receipt â there is no second receipt for a function body.
    ctx.absorb_worker_witnesses([core::mem::take(&mut child.witness)])?;

    // `sh:returnType` is informational (SHACL-AF Â§5.3): it documents/casts the
    // return and MAY be a class IRI, not a literal datatype. Enforcing it as a
    // runtime datatype constraint would spuriously reject IRI/blank-node returns,
    // so it is retained on `UserFunction` for callers but NOT enforced here.
    Ok((result, body_evidence))
}

/// Execute a resolved native (host-Rust closure) function call: arity-check the
/// arguments, then invoke the closure with the bound values.
///
/// `args` are the already-evaluated argument values in call order (a `None` cell
/// is an unbound argument). A native function declares no per-parameter
/// optionality: unlike the SPARQL-bodied path's "leading required parameters"
/// split, **any** unbound argument yields no result node at all (`Ok(None)`),
/// since the closure has no way to observe which parameter was left unbound. The
/// result is a dataset-independent [`TermValue`]; the caller interns it into the
/// parent context.
///
/// A closure that answers `Ok(None)` has raised a SPARQL expression error for this
/// one solution; it is propagated verbatim (never promoted to `Err`) so the
/// enclosing operator applies the outcome its own context calls for â `FILTER`
/// drops the solution, `BIND`/`SELECT`-expression leaves the variable unbound. See
/// [`NativeFnBody`]'s "three exits" for the specification text.
///
/// # Errors
///
/// [`EvalError::Function`] on an arity violation, and [`EvalError::FunctionOperational`]
/// on a caught panic or opaque host-returned failure. Panic messages stay fixed and
/// payload-free across worker threads; more specific typed causes propagate unchanged.
/// An arity violation stays hard on purpose: the call
/// as written cannot be evaluated at all, which is a defect in the query text
/// rather than a value this row happens not to have.
pub(crate) fn eval_native_function<D: DatasetView + Sync>(
    native: &NativeFunction,
    iri: &str,
    args: &[Option<TermValue>],
    ctx: &EvalCtx<'_, D>,
    evidence: Option<&mut Option<crate::RowEvidence>>,
) -> Result<Option<WorkspaceTerm>, EvalError> {
    let workspace = &ctx.growth;
    // Fail-fast: a wrong-count call never reaches the host closure with a short
    // or long slice.
    if !native.arity.accepts(args.len()) {
        return Err(NativeDiagnostic::error(
            NativeDiagnosticKind::Function,
            format_args!(
                "native function <{iri}> expects {} argument(s), got {}",
                native.arity,
                args.len()
            ),
            workspace,
        ));
    }

    // A native function declares no per-parameter optionality: any unbound
    // argument yields no result node rather than being handed to the closure.
    if args.iter().any(Option::is_none) {
        return Ok(None);
    }
    // Lend the closure borrows into the caller's argument buffer â no per-call
    // deep clone of the (heap-string-owning) TermValues on the scoring hot path.
    if workspace.is_bounded() && matches!(native.body, NativeBody::Resident(_)) {
        return Err(EvalError::WorkspaceUnpriced(
            "native function allocation contract",
        ));
    }
    let mut values = AdmittedVec::with_capacity(args.len(), workspace)?;
    for arg in args {
        values.push(arg.as_ref().expect("checked all-Some above"))?;
    }

    // Guard the host closure with catch_unwind: a panicking closure (dim
    // mismatch, unwrap, OOB index) must not abort a pool worker or otherwise
    // surface nondeterministically. The error message is fixed and
    // payload-free so it is identical no matter which worker panicked. Mirrors
    // `purrdf_rdf::native_codecs::parse`'s `native-codec-panic` guard.
    if let Err(stopped) = ctx.charge(crate::governor::ChargePoint::UserFunctionInvocation) {
        ctx.expression_barrier.record(stopped);
        return Ok(None);
    }
    let (result, stopped, physical_failure) = metered_native_call(
        ctx,
        crate::governor::ChargePoint::NativeFunctionWork,
        |context| {
            let call = NativeFnCall {
                iri,
                args: &values,
                context,
                workspace,
                geo: ctx.geo,
            };
            catch_unwind(AssertUnwindSafe(|| match &native.body {
                NativeBody::Resident(body) => {
                    body(&values).map(|value| value.map(WorkspaceTerm::resident))
                }
                NativeBody::Admitted(body) => body(&values, workspace),
                NativeBody::Metered(body) => body(&call),
                NativeBody::Standard(function) => {
                    crate::geo::functions::evaluate_standard(*function, &call)
                }
                NativeBody::TemporalOrder(predicate) => {
                    use purrdf_xsd::temporal::InstantOrder;
                    let work = values.iter().fold(1_u64, |total, value| {
                        let bytes = match value {
                            TermValue::Literal { lexical_form, .. } => lexical_form.len() as u64,
                            _ => 0,
                        };
                        total.saturating_add(bytes)
                    });
                    if context.charge_work(work).is_err() {
                        return Ok(None);
                    }
                    let seconds_work = crate::TemporalOrderPredicate::seconds_parse_work(&values);
                    if seconds_work != 0 && context.charge_work(seconds_work).is_err() {
                        return Ok(None);
                    }
                    let truth = match predicate.evaluate(&values, workspace)? {
                        InstantOrder::Yes => "true",
                        InstantOrder::No => "false",
                        InstantOrder::Undetermined => {
                            if let Some(evidence) = evidence {
                                *evidence = Some(
                                    ctx.evidence_owner()?
                                        .query_owner(workspace)?
                                        .undecided_reasons(core::iter::empty())?,
                                );
                            }
                            return Ok(None);
                        }
                    };
                    workspace
                        .literal(truth, purrdf_xsd::XsdDatatype::Boolean.iri())
                        .map(Some)
                }
            }))
        },
    );
    // The actual physical account's first failure outranks an observed governor.
    // Never render a second diagnostic after admission has already stopped.
    if let Some(error) = physical_failure {
        drop(result);
        return Err(error);
    }
    if workspace.has_failed() {
        return match result {
            Ok(Err(error)) => Err(error),
            _ => Err(EvalError::WorkspaceStopped),
        };
    }
    if let Some(stopped) = stopped {
        drop(result);
        ctx.expression_barrier.record(stopped);
        return Ok(None);
    }
    match result {
        Ok(inner_result) => inner_result.map_err(EvalError::preserve_function_failure),
        Err(_) => Err(NativeDiagnostic::error(
            NativeDiagnosticKind::FunctionOperational,
            format_args!("native function <{iri}> panicked"),
            workspace,
        )),
    }
}

/// Execute a resolved dataset-aware (expression-bodied) function call: arity-check
/// the arguments, obtain the calling query's focus graph, bound the re-entrancy
/// depth, then invoke the closure.
///
/// # Why this cannot reuse the native path
///
/// A [`NativeFunction`] is a pure function of its argument values, so the evaluator
/// hands it nothing else. An expression-bodied function is a SHACL node expression,
/// and `evalExpr(expr, focusGraph, focusNode, scope)` is a function OF a graph â so
/// the graph must travel with the call, and a call that has no graph to evaluate
/// against cannot be answered at all.
///
/// # Fail-closed, twice
///
/// * **No focus graph.** When the calling query supplied none
///   ([`QueryOptions::focus_graph`](crate::QueryOptions::focus_graph) left `None`) the
///   call is a hard [`EvalError::Function`], never `Ok(None)`. `Ok(None)` is SPARQL's
///   "this expression had an error, treat the value as unbound", and using it here
///   would make a function that could not be evaluated indistinguishable from one
///   that evaluated to nothing â a silent wrong answer.
/// * **Re-entrancy.** A node-expression body can call back into query evaluation,
///   which can call this function again. The same caller-selected logical depth
///   policy applies, and the depth is handed to the callee so a callee that leaves and re-enters
///   the evaluator ([`QueryOptions::call_depth`](crate::QueryOptions::call_depth))
///   keeps counting rather than restarting at zero. The physical stack check at
///   this host callback remains active even when the logical ceiling is removed.
///
/// # Errors
///
/// [`EvalError::Function`] on an arity violation or an absent focus graph, and
/// [`EvalError::FunctionOperational`] on a depth-bound breach, a caught panic or an
/// opaque host-returned failure. More specific typed causes propagate unchanged.
pub(crate) fn eval_expr_function<D: DatasetView + Sync>(
    func: &ExprFunction,
    iri: &str,
    args: &[Option<TermValue>],
    ctx: &mut EvalCtx<'_, D>,
) -> Result<Option<WorkspaceTerm>, EvalError> {
    let workspace = ctx.workspace.capability();
    if !func.arity.accepts(args.len()) {
        return Err(NativeDiagnostic::error(
            NativeDiagnosticKind::Function,
            format_args!(
                "expression-bodied function <{iri}> expects {} argument(s), got {}",
                func.arity,
                args.len()
            ),
            &workspace,
        ));
    }
    let Some(focus_graph) = ctx.focus_graph else {
        return Err(NativeDiagnostic::error(
            NativeDiagnosticKind::Function,
            format_args!(
                "expression-bodied function <{iri}> needs the focus graph its body is evaluated \
             against, and this query supplied none (QueryOptions::focus_graph); the call is \
             refused rather than answered from a graph it never read"
            ),
            &workspace,
        ));
    };
    let Some(depth) = ctx.next_udf_depth()? else {
        return Ok(None);
    };
    if workspace.is_bounded() && matches!(func.body, ExprBody::Resident(_)) {
        return Err(EvalError::WorkspaceUnpriced(
            "expression function allocation contract",
        ));
    }
    crate::stack::check("expression-bodied user function callback")?;
    let relations = core::cell::RefCell::new(RelationWitness::default());
    let invocation_context = ctx
        .user_functions
        .invocation_context
        .as_ref()
        .map(InvocationContext::retain)
        .transpose()?;
    let call = ExprFnCall {
        invocation_context: invocation_context.as_deref(),
        relations: &relations,
        iri,
        args,
        focus_graph,
        depth,
    };
    // The same `catch_unwind` contract the native path documents: a panicking host
    // closure must not abort a worker or surface nondeterministically, and the
    // message is fixed and payload-free so it does not depend on which thread ran.
    let result = match catch_unwind(AssertUnwindSafe(|| match &func.body {
        ExprBody::Resident(body) => body(&call).map(|value| value.map(WorkspaceTerm::resident)),
        ExprBody::Admitted(body) => body(&call, &workspace),
    })) {
        Ok(inner_result) => inner_result.map_err(EvalError::preserve_function_failure),
        Err(_) => Err(NativeDiagnostic::error(
            NativeDiagnosticKind::FunctionOperational,
            format_args!("expression-bodied function <{iri}> panicked"),
            &workspace,
        )),
    };

    // Whatever the body recorded reaches the caller's receipt, and it does so on
    // EVERY exit — including the error and panic ones. A relation that served this
    // query really served it; whether the body then failed to produce a value is a
    // fact about the body, not about the index that answered. Dropping the
    // attestation because the call errored would be the silent-drop this channel
    // exists to prevent, arriving through the failure path instead of the happy one.
    let witness = relations.into_inner();
    let witness_result = if witness.is_empty() {
        Ok(())
    } else {
        ctx.absorb_worker_witnesses([witness])
    };
    // The original function failure wins over a derived receipt refusal.
    result.and_then(|value| witness_result.map(|()| value))
}

fn function_body_evidence<D: DatasetView + Sync>(
    outcome: &Outcome<D::Id>,
    child: &EvalCtx<'_, D>,
) -> Result<Option<crate::RowEvidence>, EvalError> {
    let rows = match outcome {
        Outcome::Solutions(rows) => Some(rows),
        Outcome::Boolean(_) => child.evidence_answer.as_ref(),
        Outcome::Graph(_) => None,
    };
    let Some(rows) = rows else {
        return if child.evidence_input.is_some() {
            Err(EvalError::internal(
                "SPARQL function lost its original evidence rows",
            ))
        } else {
            Ok(None)
        };
    };
    if !child.may_have_evidence()
        && !rows.rows.may_have_evidence_attachment()
        && rows.rows.search_evidence().is_virtual()
    {
        return Ok(None);
    }
    child
        .existential_evidence(
            rows.rows.iter().map(crate::solution::RetainedRow::evidence),
            rows.rows.search_evidence(),
        )
        .map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::sync::Arc;

    use purrdf_core::{
        RdfDataset, RdfDatasetBuilder, RdfLiteral, ResourceDimension, SparqlRequest, SparqlResult,
        TermValue, TrippedGovernor,
    };

    use crate::{
        GovernedOutcome, GovernorState, NativeSparqlEngine, PartialAnswers, QueryGovernors,
        QueryOptions,
    };

    #[test]
    fn native_empty_ask_body_keeps_original_incomplete_search_like_exists() {
        use purrdf_core::evidence::{
            EvidenceRecord, Frame, Information, InformationMap, SearchCompleteness,
        };
        use purrdf_lex::allocation::{Memory, Resident};
        let dataset = RdfDatasetBuilder::new().freeze().unwrap();
        let mut child = EvalCtx::new(&dataset);
        let query = crate::QueryEvidence::new(&child.growth).unwrap();
        let search = query
            .retain(
                &EvidenceRecord::from_parts(
                    &InformationMap::default(),
                    SearchCompleteness::Undetermined,
                    &Frame::actual(),
                    &[],
                    &[],
                    &mut Memory::new(&mut Resident),
                )
                .unwrap(),
            )
            .unwrap();
        let schema = crate::solution::VarSchema::default()
            .shared_admitted(&child.growth)
            .unwrap();
        let mut rows = crate::solution::SolutionSeq::empty(schema);
        rows.rows.retain_search_evidence(search.clone());
        child.evidence_answer = Some(rows);
        assert!(child.evidence_input.is_none());
        let body = function_body_evidence(&Outcome::Boolean(false), &child)
            .unwrap()
            .unwrap();
        let direct = child
            .existential_evidence(std::iter::empty(), &search)
            .unwrap();
        assert!(body.same_attachment(&direct));
        body.with_record(|record| {
            assert_eq!(record.information().fallback(), Information::Neither);
            assert_eq!(record.completeness(), SearchCompleteness::Undetermined);
        })
        .unwrap();
    }

    const EX_INC: &str = "http://example.org/ns#inc";
    const EX_EVEN: &str = "http://example.org/ns#isEven";
    const EX_LOOP: &str = "http://example.org/ns#loop";
    const EX_NATIVE_INC: &str = "http://example.org/ns#nativeInc";
    const EX_NATIVE_ERR: &str = "http://example.org/ns#nativeErr";
    const EX_NATIVE_PANIC: &str = "http://example.org/ns#nativePanic";
    const EX_NATIVE_ARITY: &str = "http://example.org/ns#nativeArity";
    const EX_NATIVE_UNBOUND: &str = "http://example.org/ns#nativeUnbound";
    const EX_NATIVE_COLLIDE: &str = "http://example.org/ns#nativeCollide";
    const EX_SPARQL_ONLY: &str = "http://example.org/ns#sparqlOnly";
    const EX_NATIVE_ONLY: &str = "http://example.org/ns#nativeOnly";
    const EX_SCORE: &str = "http://example.org/ns#score";
    const EX_SCORE_NAN: &str = "http://example.org/ns#scoreNan";
    const EX_VAL: &str = "http://example.org/ns#val";
    const EX_SUBJECT_PREFIX: &str = "http://example.org/ns#s";
    const EX_EXPR_COUNT: &str = "http://example.org/ns#exprCount";

    const EX_NATIVE_EVEN: &str = "http://example.org/ns#nativeEven";

    use purrdf_xsd::datatype::XSD_BOOLEAN;
    use purrdf_xsd::datatype::XSD_DOUBLE;
    use purrdf_xsd::datatype::XSD_INTEGER;

    /// A native closure that adds one to its sole integer-literal argument.
    ///
    /// Both argument refusals take the `Ok(None)` exit rather than `Err`: an
    /// argument of the wrong type is a SPARQL expression error scoped to the one
    /// solution ([`NativeFnBody`]), not a reason to fail the query.
    fn inc_native_body() -> NativeFnBody {
        Arc::new(|args: &[&TermValue]| {
            let TermValue::Literal { lexical_form, .. } = args[0] else {
                return Ok(None);
            };
            let Ok(n) = lexical_form.parse::<i64>() else {
                return Ok(None);
            };
            Ok(Some(TermValue::typed_literal(
                (n + 1).to_string(),
                XSD_INTEGER,
            )))
        })
    }

    fn empty_dataset() -> Arc<RdfDataset> {
        RdfDatasetBuilder::new().freeze().expect("freeze")
    }

    /// A two-triple dataset, so a dataset-aware closure that answers the graph's
    /// size has a size that could not have come from anywhere else.
    fn dataset_with_two_triples() -> Arc<RdfDataset> {
        let mut builder = RdfDatasetBuilder::new();
        let predicate = builder.intern_iri(EX_VAL).unwrap();
        let object = builder
            .intern_literal(RdfLiteral::typed("1", XSD_INTEGER))
            .unwrap();
        for local in ["a", "b"] {
            let subject = builder
                .intern_iri(&format!("{EX_SUBJECT_PREFIX}{local}"))
                .unwrap();
            builder.push_quad(subject, predicate, object, None).unwrap();
        }
        builder.freeze().expect("freeze")
    }

    /// A trivial SPARQL-bodied function, for the cross-kind collision guard.
    fn select_body_function() -> UserFunction {
        UserFunction {
            params: Vec::new(),
            required: 0,
            body: body_text("SELECT (1 AS ?result) WHERE {}"),
            kind: UserFnBody::Select,
            return_constraint: TypeConstraint::default(),
        }
    }

    /// A native closure that parses its literal argument as `f64` and divides it
    /// by `divisor`, returning an `xsd:double`. Pure math over the argument
    /// value, so it is honestly `Volatility::Stable`.
    fn ratio_score_native_body(divisor: f64) -> NativeFnBody {
        Arc::new(move |args: &[&TermValue]| {
            let TermValue::Literal { lexical_form, .. } = args[0] else {
                return Ok(None);
            };
            let Ok(n) = lexical_form.parse::<f64>() else {
                return Ok(None);
            };
            Ok(Some(TermValue::typed_literal(
                (n / divisor).to_string(),
                XSD_DOUBLE,
            )))
        })
    }

    /// A native closure returning `xsd:double` `NaN` for a non-positive argument
    /// and `arg / 5.0` otherwise â used to exercise `ORDER BY`'s handling of
    /// `NaN` scores.
    fn nan_score_native_body() -> NativeFnBody {
        Arc::new(|args: &[&TermValue]| {
            let TermValue::Literal { lexical_form, .. } = args[0] else {
                return Ok(None);
            };
            let Ok(n) = lexical_form.parse::<f64>() else {
                return Ok(None);
            };
            let score = if n <= 0.0 { f64::NAN } else { n / 5.0 };
            Ok(Some(TermValue::typed_literal(
                score.to_string(),
                XSD_DOUBLE,
            )))
        })
    }

    /// A dataset of `n` subjects `ex:s1..ex:sN`, each with an integer `ex:val`
    /// property `1..=n`.
    fn scored_dataset(n: usize) -> Arc<RdfDataset> {
        let mut b = RdfDatasetBuilder::new();
        let val_pred = b.intern_iri(EX_VAL).unwrap();
        for i in 1..=n {
            let s = b.intern_iri(&format!("{EX_SUBJECT_PREFIX}{i}")).unwrap();
            let v = b
                .intern_literal(RdfLiteral::typed(i.to_string(), XSD_INTEGER.to_owned()))
                .unwrap();
            b.push_quad(s, val_pred, v, None).unwrap();
        }
        b.freeze().expect("freeze")
    }

    /// Run `query` and collect the bound `?s` (sole projected column) IRIs of
    /// every solution row as an unordered set.
    fn run_subject_set(
        ds: &Arc<RdfDataset>,
        query: &str,
        registry: &UserFunctionRegistry,
    ) -> BTreeSet<String> {
        run_subject_rows(ds, query, registry).into_iter().collect()
    }

    /// Run `query` and collect the bound `?s` (sole projected column) IRIs of
    /// every solution row in result order.
    fn run_subject_rows(
        ds: &Arc<RdfDataset>,
        query: &str,
        registry: &UserFunctionRegistry,
    ) -> Vec<String> {
        let result = NativeSparqlEngine::new()
            .query_with_options_view(
                ds,
                SparqlRequest {
                    query,
                    base_iri: None,
                    substitutions: &[],
                },
                &QueryOptions {
                    functions: &BoundFunctionRegistry::bound_for_test(registry.clone()),
                    ..QueryOptions::EMPTY
                },
            )
            .expect("query");
        match result {
            SparqlResult::Solutions { rows, .. } => rows
                .into_iter()
                .map(|row| match row[0].as_ref().expect("bound subject") {
                    TermValue::Iri(iri) => iri.clone(),
                    other => panic!("expected an IRI subject, got {other:?}"),
                })
                .collect(),
            other => panic!("expected solutions, got {other:?}"),
        }
    }

    /// A fixture body, stored the way a real declaration stores one: as text.
    /// Parsing happens at bind time, against the environment in force — there is
    /// no parse a fixture could do here that would be the right one for every
    /// environment the fixture is later bound against.
    fn body_text(body: &str) -> Arc<str> {
        Arc::from(body)
    }

    fn int_param(var: &str) -> UserFnParam {
        UserFnParam {
            var: var.to_owned(),
            constraint: TypeConstraint::default(),
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    mod invocation_admission {
        use super::*;

        #[derive(Debug)]
        struct InvocationCause(Arc<str>, Option<Arc<std::sync::atomic::AtomicU64>>);

        impl core::fmt::Display for InvocationCause {
            fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                // Fault injection happens after raw evaluator reduction and at
                // diagnostic rendering, before the final carrier checkpoint.
                if let Some(generation) = &self.1 {
                    generation.store(9, std::sync::atomic::Ordering::Relaxed);
                }
                f.write_str("invocation refused")
            }
        }

        impl std::error::Error for InvocationCause {}

        impl purrdf_hash::error::StructuredError for InvocationCause {
            fn visit<'error>(
                &'error self,
                visitor: &mut dyn purrdf_hash::error::ErrorVisitor<'error>,
            ) {
                let Self(body, _fault_injection) = self;
                visitor.variant("test-invocation-cause");
                visitor.value(Some("body"), purrdf_hash::error::ErrorValue::Text(body));
            }
        }

        /// A native-only admission oracle. All refused bodies have the same Display
        /// message; the observer must recover their actual typed body identities.
        struct InvocationCall {
            parameters: Vec<String>,
            thread: std::thread::ThreadId,
        }

        #[derive(Default)]
        struct InvocationLaw {
            refused: Vec<Arc<str>>,
            calls: std::sync::Mutex<Vec<InvocationCall>>,
            observed: std::sync::Mutex<Vec<Arc<str>>>,
            concurrent_calls: Option<std::sync::Barrier>,
            source_generation: Option<Arc<std::sync::atomic::AtomicU64>>,
        }

        impl UserFunctionAdmission for InvocationLaw {
            fn admit(
                &self,
                function: &UserFunction,
                query: &purrdf_sparql_algebra::Query,
            ) -> Result<(), UserFunctionRefusal> {
                let parsed = purrdf_sparql_algebra::SparqlParser::new()
                    .parse_query(&function.body)
                    .expect("fixture body parses without substitutions");
                assert_eq!(query, &parsed, "admission must see the original query");
                self.calls.lock().expect("calls").push(InvocationCall {
                    parameters: function.params.iter().map(|p| p.var.clone()).collect(),
                    thread: std::thread::current().id(),
                });
                if let Some(barrier) = &self.concurrent_calls {
                    barrier.wait();
                }
                if self.refused.contains(&function.body) {
                    Err(UserFunctionRefusal::new(InvocationCause(
                        Arc::clone(&function.body),
                        self.source_generation.clone(),
                    )))
                } else {
                    Ok(())
                }
            }

            fn observe_refusal(&self, refusal: &UserFunctionRefusal) {
                let exact = refusal
                    .cause()
                    .downcast_ref::<InvocationCause>()
                    .expect("exact invocation cause survives the evaluator");
                self.observed
                    .lock()
                    .expect("observed")
                    .push(Arc::clone(&exact.0));
            }
        }

        #[test]
        fn invocation_refusal_retains_exact_source_and_clone_identity() {
            use std::error::Error;
            let first = UserFunctionRefusal::new(InvocationCause(body_text("first"), None));
            let same = first.clone();
            let other = UserFunctionRefusal::new(InvocationCause(body_text("second"), None));
            assert_eq!(first, same);
            assert_ne!(first, other);
            assert_eq!(first.to_string(), other.to_string());
            let error = EvalError::FunctionAdmission(first);
            assert_eq!(error.clone(), error);
            assert_eq!(error.diagnostic_code(), None);
            assert_eq!(
                crate::protocol::FailureCode::from(&error),
                crate::protocol::FailureCode::Evaluation
            );
            assert_eq!(
                error
                    .source()
                    .expect("source")
                    .downcast_ref::<InvocationCause>()
                    .expect("typed cause")
                    .0
                    .as_ref(),
                "first"
            );
        }

        #[test]
        fn invocation_law_observes_actual_calls_and_all_optional_parameters() {
            let body = body_text("SELECT (?n AS ?result) WHERE {}");
            let mut registry = UserFunctionRegistry::default();
            registry.insert(
                EX_INC,
                UserFunction {
                    params: vec![int_param("n"), int_param("optional")],
                    required: 1,
                    body: Arc::clone(&body),
                    kind: UserFnBody::Select,
                    return_constraint: TypeConstraint::default(),
                },
            );
            let bound = BoundFunctionRegistry::bound_for_test(registry);
            let exact = Arc::new(InvocationLaw {
                refused: vec![body],
                ..InvocationLaw::default()
            });
            let law: Arc<dyn UserFunctionAdmission> = exact.clone();
            let dataset = empty_dataset();
            let engine = NativeSparqlEngine::new();
            for projection in [
                format!("IF(false, <{EX_INC}>(1), 7)"),
                format!("<{EX_INC}>(?missing)"),
            ] {
                let query = format!("SELECT ({projection} AS ?v) WHERE {{}}");
                engine
                    .query_with_options_view(
                        &dataset,
                        SparqlRequest {
                            query: &query,
                            base_iri: None,
                            substitutions: &[],
                        },
                        &QueryOptions::EMPTY
                            .with_functions(&bound)
                            .with_user_function_admission(&law),
                    )
                    .expect("not invoked");
            }
            assert!(exact.calls.lock().expect("calls").is_empty());
            assert!(exact.observed.lock().expect("observed").is_empty());
            let query = format!("SELECT (<{EX_INC}>(3) AS ?v) WHERE {{}}");
            let request = SparqlRequest {
                query: &query,
                base_iri: None,
                substitutions: &[],
            };
            engine
                .query_with_options_view(
                    &dataset,
                    request,
                    &QueryOptions::EMPTY.with_functions(&bound),
                )
                .expect("ordinary execution has no admission callback");
            assert!(exact.calls.lock().expect("calls").is_empty());
            engine
                .query_with_options_view(
                    &dataset,
                    request,
                    &QueryOptions::EMPTY
                        .with_functions(&bound)
                        .with_user_function_admission(&law),
                )
                .expect_err("actual invocation refuses");
            let calls = exact.calls.lock().expect("calls");
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].parameters, ["n", "optional"]);
            assert_eq!(exact.observed.lock().expect("observed").len(), 1);
        }

        struct InvocationSource {
            page: Arc<RdfDataset>,
            generation: Arc<std::sync::atomic::AtomicU64>,
        }

        impl purrdf_core::PageProvider for InvocationSource {
            fn page_count(&self) -> u64 {
                1
            }

            fn generation(&self) -> purrdf_core::PageGeneration {
                purrdf_core::PageGeneration(
                    self.generation.load(std::sync::atomic::Ordering::Relaxed),
                )
            }

            fn materialize(
                &self,
                _: purrdf_core::PageId,
            ) -> Result<purrdf_core::PageMaterialization, purrdf_core::PageFault> {
                Ok(purrdf_core::PageMaterialization::new(
                    Arc::clone(&self.page),
                    purrdf_core::PageProvider::generation(self),
                    0,
                ))
            }
        }

        /// The provider changes generation while rendering the selected query
        /// diagnostic, after raw evaluation has returned. No data page is read:
        /// the actual final carrier checkpoint must select the source failure
        /// over that diagnostic and withhold its losing invocation capsule.
        #[test]
        fn invocation_observation_waits_for_final_source_checkpoint() {
            use crate::{FallibleSparqlError, GovernorState, QueryGovernors};
            use purrdf_core::{PageGeneration, PagedDataset, PagedQueryError, PagedQueryLimits};

            let body = body_text("SELECT (11 AS ?result) WHERE {}");
            let mut registry = UserFunctionRegistry::default();
            registry.insert(
                EX_INC,
                UserFunction {
                    body: Arc::clone(&body),
                    ..select_body_function()
                },
            );
            let bound = BoundFunctionRegistry::bound_for_test(registry);
            let query = format!("SELECT (<{EX_INC}>() AS ?v) WHERE {{}}");
            let construct = format!(
                "CONSTRUCT {{ <http://example.org/s> <http://example.org/p> ?v }} WHERE {{ BIND(<{EX_INC}>() AS ?v) }}"
            );
            let engine = NativeSparqlEngine::new();
            let prepared = engine.prepare_query(&query, None).expect("prepared query");
            let graph = engine
                .prepare_query(&construct, None)
                .expect("prepared graph");
            for entry in [
                "query",
                "prepared",
                "governed",
                "prepared-governed",
                "operation",
                "explain",
                "execute",
                "construct",
            ] {
                for fail_source in [false, true] {
                    let generation = Arc::new(std::sync::atomic::AtomicU64::new(8));
                    let paged = PagedDataset::from_provider(Arc::new(InvocationSource {
                        page: empty_dataset(),
                        generation: Arc::clone(&generation),
                    }))
                    .expect("seal source at generation eight");
                    let view = paged.query_view(PagedQueryLimits::UNBOUNDED);
                    let exact = Arc::new(InvocationLaw {
                        refused: vec![Arc::clone(&body)],
                        source_generation: fail_source.then(|| Arc::clone(&generation)),
                        ..InvocationLaw::default()
                    });
                    let law: Arc<dyn UserFunctionAdmission> = exact.clone();
                    let options = QueryOptions::EMPTY
                        .with_functions(&bound)
                        .with_user_function_admission(&law);
                    let request = SparqlRequest {
                        query: &query,
                        base_iri: None,
                        substitutions: &[],
                    };
                    let state = Arc::new(GovernorState::new(&QueryGovernors::METERED));
                    let error = match entry {
                        "query" => engine
                            .query_fallible_view(&view, request, &options)
                            .map(|_| ()),
                        "prepared" => engine
                            .query_prepared_fallible_view(&view, &prepared, &[], &options)
                            .map(|_| ()),
                        "governed" => engine
                            .query_governed_fallible_view(
                                &view,
                                request,
                                &options,
                                &QueryGovernors::METERED,
                            )
                            .map(|_| ())
                            .map_err(|error| error.map_evidence(|evidence| evidence.view)),
                        "prepared-governed" => engine
                            .query_prepared_governed_fallible_view(
                                &view,
                                &prepared,
                                &[],
                                &options,
                                &QueryGovernors::METERED,
                            )
                            .map(|_| ())
                            .map_err(|error| error.map_evidence(|evidence| evidence.view)),
                        "operation" => engine
                            .query_prepared_governed_fallible_in_operation(
                                &view,
                                &prepared,
                                &[],
                                &options,
                                &state,
                            )
                            .map(|_| ())
                            .map_err(|error| error.map_evidence(|evidence| evidence.view)),
                        "explain" => engine
                            .explain_query_with_options_fallible_view(&view, &query, None, &options)
                            .map(|_| ()),
                        "execute" => {
                            let mut execution = engine
                                .prepare_execution(&query, None, &[], &options)
                                .expect("prepared execution");
                            engine
                                .execute_fallible(&mut execution, &view, &options, |_| ())
                                .map(|_| ())
                        }
                        "construct" => engine
                            .construct_prepared_fallible_in_operation_into_view(
                                &view,
                                &graph,
                                &[],
                                &options,
                                &state,
                                &mut RdfDatasetBuilder::new(),
                            )
                            .map(|_| ())
                            .map_err(|error| error.map_evidence(|evidence| evidence.view)),
                        _ => unreachable!("the entries above name actual public execution doors"),
                    }
                    .expect_err("invocation or its final source checkpoint refuses");
                    assert_eq!(exact.calls.lock().expect("calls").len(), 1, "{entry}");
                    assert!(error.evidence().requested_pages.is_empty(), "{entry}");
                    if fail_source {
                        assert!(
                            matches!(
                                error,
                                FallibleSparqlError::Operational {
                                    error: PagedQueryError::StaleGeneration {
                                        page: None,
                                        expected: PageGeneration(8),
                                        actual: PageGeneration(9),
                                    },
                                    ..
                                }
                            ),
                            "{entry}: {error:?}"
                        );
                        assert!(
                            exact.observed.lock().expect("observed").is_empty(),
                            "{entry}: source failure must discard the losing query cause"
                        );
                    } else {
                        assert!(
                            matches!(error, FallibleSparqlError::Query { .. }),
                            "{entry}: {error:?}"
                        );
                        assert_eq!(
                            *exact.observed.lock().expect("observed"),
                            [Arc::clone(&body)],
                            "{entry}: ready source publishes the exact invocation cause"
                        );
                    }
                }
            }
        }

        #[test]
        fn invocation_law_is_inherited_by_nested_function_children() {
            let inner = body_text("SELECT (11 AS ?result) WHERE {}");
            let outer = body_text(&format!("SELECT (<{EX_INC}>() AS ?result) WHERE {{}}"));
            let mut registry = UserFunctionRegistry::default();
            for (iri, body) in [(EX_INC, Arc::clone(&inner)), (EX_LOOP, outer)] {
                registry.insert(
                    iri,
                    UserFunction {
                        body,
                        ..select_body_function()
                    },
                );
            }
            let bound = BoundFunctionRegistry::bound_for_test(registry);
            let exact = Arc::new(InvocationLaw {
                refused: vec![Arc::clone(&inner)],
                ..InvocationLaw::default()
            });
            let law: Arc<dyn UserFunctionAdmission> = exact.clone();
            let query = format!("SELECT (<{EX_LOOP}>() AS ?v) WHERE {{}}");
            NativeSparqlEngine::new()
                .query_with_options_view(
                    &empty_dataset(),
                    SparqlRequest {
                        query: &query,
                        base_iri: None,
                        substitutions: &[],
                    },
                    &QueryOptions::EMPTY
                        .with_functions(&bound)
                        .with_user_function_admission(&law),
                )
                .expect_err("nested invocation refuses");
            assert_eq!(exact.calls.lock().expect("calls").len(), 2);
            assert_eq!(*exact.observed.lock().expect("observed"), [inner]);
        }

        /// Exercise the production indexed worker primitive with actual forked
        /// evaluator contexts. Ordinary group routing remains conservative: a
        /// SPARQL-bodied function is not made parallel-safe by this admission hook.
        #[test]
        fn invocation_worker_errors_select_exact_canonical_cause_before_observation() {
            let first = body_text("SELECT (11 AS ?result) WHERE {}");
            let second = body_text("SELECT (22 AS ?result) WHERE {}");
            let mut registry = UserFunctionRegistry::default();
            for (iri, body) in [(EX_INC, Arc::clone(&first)), (EX_EVEN, Arc::clone(&second))] {
                registry.insert(
                    iri,
                    UserFunction {
                        body,
                        ..select_body_function()
                    },
                );
            }
            registry.register_native(
                EX_NATIVE_ERR,
                Arity::Exact(0),
                Volatility::Stable,
                Arc::new(|_| Err(EvalError::function("earlier host failure"))),
            );
            let bound = BoundFunctionRegistry::bound_for_test(registry);
            let dataset = empty_dataset();
            let pool = purrdf_par::Pool::builder()
                .threads(2)
                .build()
                .expect("two-worker test pool");
            for (iris, expected) in [([EX_INC, EX_EVEN], &first), ([EX_EVEN, EX_INC], &second)] {
                let exact = Arc::new(InvocationLaw {
                    refused: vec![Arc::clone(&first), Arc::clone(&second)],
                    concurrent_calls: Some(std::sync::Barrier::new(2)),
                    ..InvocationLaw::default()
                });
                let law: Arc<dyn UserFunctionAdmission> = exact.clone();
                let queries: Vec<_> = iris
                    .into_iter()
                    .map(|iri| {
                        purrdf_sparql_algebra::SparqlParser::new()
                            .parse_query(&format!("SELECT (<{iri}>() AS ?v) WHERE {{}}"))
                            .expect("worker query parses")
                    })
                    .collect();
                let error = pool
                    .install(|| {
                        let _parallel = crate::parallel::force_parallel_for_test(true);
                        let _chunk = crate::parallel::force_chunk_size_for_test(1);
                        let parent = EvalCtx::new(&dataset)
                            .with_user_functions(&bound)
                            .with_user_function_admission(Some(&law));
                        let result: Result<(Vec<()>, purrdf_core::SmallVec<[(); 1]>), EvalError> =
                            crate::parallel::par_chunk_try_map_init(
                                false,
                                &queries,
                                || {
                                    parent
                                        .fork_copy_for_test()
                                        .expect("resident worker owner admission")
                                },
                                |child, _rows, query| {
                                    evaluate_query_evaluated(query, child)?;
                                    Ok(())
                                },
                                |_| (),
                            );
                        result.expect_err("both worker queries refuse")
                    })
                    .expect("the pool is installed from outside every pool");
                let calls = exact.calls.lock().expect("calls");
                assert_eq!(calls.len(), 2);
                assert_ne!(
                    calls[0].thread, calls[1].thread,
                    "actual distinct workers invoked admission"
                );
                assert!(
                    exact.observed.lock().expect("observed").is_empty(),
                    "workers do not publish diagnostic causes"
                );
                let EvalError::FunctionAdmission(ref refusal) = error else {
                    panic!("expected retained invocation refusal, got {error:?}");
                };
                assert_eq!(
                    &refusal
                        .cause()
                        .downcast_ref::<InvocationCause>()
                        .expect("typed worker cause")
                        .0,
                    expected
                );
                assert_eq!(
                    crate::engine::eval_diagnostic_code(&error, "native-sparql-query-eval"),
                    "native-sparql-query-eval"
                );
                assert_eq!(
                    *exact.observed.lock().expect("observed"),
                    [Arc::clone(expected)]
                );
            }

            let exact = Arc::new(InvocationLaw {
                refused: vec![Arc::clone(&second)],
                ..InvocationLaw::default()
            });
            let law: Arc<dyn UserFunctionAdmission> = exact.clone();
            let queries: Vec<_> = [EX_NATIVE_ERR, EX_EVEN]
                .into_iter()
                .map(|iri| {
                    purrdf_sparql_algebra::SparqlParser::new()
                        .parse_query(&format!("SELECT (<{iri}>() AS ?v) WHERE {{}}"))
                        .expect("worker query parses")
                })
                .collect();
            let error = pool
                .install(|| {
                    let _parallel = crate::parallel::force_parallel_for_test(true);
                    let _chunk = crate::parallel::force_chunk_size_for_test(1);
                    let parent = EvalCtx::new(&dataset)
                        .with_user_functions(&bound)
                        .with_user_function_admission(Some(&law));
                    let result: Result<(Vec<()>, purrdf_core::SmallVec<[(); 1]>), EvalError> =
                        crate::parallel::par_chunk_try_map_init(
                            false,
                            &queries,
                            || {
                                parent
                                    .fork_copy_for_test()
                                    .expect("resident worker owner admission")
                            },
                            |child, _rows, query| {
                                evaluate_query_evaluated(query, child)?;
                                Ok(())
                            },
                            |_| (),
                        );
                    result.expect_err("earlier host worker fails")
                })
                .expect("the pool is installed from outside every pool");
            assert_eq!(
                error,
                EvalError::function_operational("earlier host failure")
            );
            assert_eq!(
                crate::engine::eval_diagnostic_code(&error, "native-sparql-query-eval"),
                EvalError::FUNCTION_OPERATIONAL_CODE
            );
            assert_eq!(exact.calls.lock().expect("calls").len(), 1);
            assert!(
                exact.observed.lock().expect("observed").is_empty(),
                "losing typed worker cause must not replace the earlier failure"
            );
        }

        #[test]
        fn ordinary_group_routing_keeps_sparql_functions_serial_and_observes_actual_error() {
            let first = body_text("SELECT (11 AS ?result) WHERE {}");
            let second = body_text("SELECT (22 AS ?result) WHERE {}");
            let mut registry = UserFunctionRegistry::default();
            for (iri, body) in [(EX_INC, Arc::clone(&first)), (EX_EVEN, Arc::clone(&second))] {
                registry.insert(
                    iri,
                    UserFunction {
                        body,
                        ..select_body_function()
                    },
                );
            }
            let bound = BoundFunctionRegistry::bound_for_test(registry);
            let exact = Arc::new(InvocationLaw {
                refused: vec![Arc::clone(&first), Arc::clone(&second)],
                ..InvocationLaw::default()
            });
            let law: Arc<dyn UserFunctionAdmission> = exact.clone();
            let query = format!(
                "SELECT ?g (SUM(IF(?g = 1, <{EX_INC}>(), <{EX_EVEN}>())) AS ?v) WHERE {{ VALUES ?g {{ 1 2 }} }} GROUP BY ?g"
            );
            let parsed = purrdf_sparql_algebra::SparqlParser::new()
                .parse_query(&query)
                .expect("group parses");
            let dataset = empty_dataset();
            let context = EvalCtx::new(&dataset)
                .with_user_functions(&bound)
                .with_user_function_admission(Some(&law));
            assert!(
                !context.pattern_is_parallel_safe(crate::eval::query_pattern(&parsed)),
                "admission must not weaken the existing function safety gate"
            );
            let caller = std::thread::current().id();
            let _parallel = crate::parallel::force_parallel_for_test(true);
            NativeSparqlEngine::new()
                .query_with_options_view(
                    &dataset,
                    SparqlRequest {
                        query: &query,
                        base_iri: None,
                        substitutions: &[],
                    },
                    &QueryOptions::EMPTY
                        .with_functions(&bound)
                        .with_user_function_admission(&law),
                )
                .expect_err("first actual function refuses");
            let calls = exact.calls.lock().expect("calls");
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].thread, caller);
            assert_eq!(*exact.observed.lock().expect("observed"), [first]);
        }
    }

    // ── the pre-binding soundness envelope at THIS call site ──────────────────
    //
    // [`eval_user_function`] pre-binds a call's arguments into the declared body
    // through `crate::substitute::apply_shacl_prebinding`. It is the third of the
    // three pre-binding call sites, and it was the one with no envelope coverage:
    // the engine's `&str` query door (`crate::engine`'s `prebinding_*` tests) and
    // the prepared handle (`tests/prepared_execution.rs`) each pin this envelope
    // already, and neither of them covers this one.
    //
    // They do not, and the reason is worth stating rather than assuming. The
    // envelope is a property of the REWRITE, but what reaches the rewrite is a
    // property of the CALL SITE: here the probe list is built from the function's
    // declared parameters in call order, with an unbound optional argument dropped
    // and a mandatory one short-circuiting the whole call — a construction neither
    // other site performs. A defect in that construction (a parameter list that
    // repeats a name, an argument whose kind the pushdown must refuse) produces a
    // silently different ANSWER from this function, and no test of the other two
    // doors can see it.
    //
    // Four of the envelope's five clauses are observable here and are pinned below.
    // The fifth — that the pushdown runs BEFORE the seed — is not, and deliberately
    // gets no test: once both halves have run, the order they ran in is invisible
    // in the answer, which is exactly why `crate::engine`'s
    // `prebinding_pushdown_runs_before_the_seed` asserts it against the PRODUCED
    // ALGEBRA rather than against a result. This call site builds its rewritten body
    // as a local and hands it straight to evaluation, exposing no algebra to assert
    // on, so an answer-shaped test for that clause here would pass whether or not
    // the rule held — a test that cannot fail for the reason it states. The clause
    // is a property of `apply_shacl_prebinding` itself, and this site calls that very
    // function, so it is pinned where it is observable and not restated where it is
    // not.

    /// The namespace of the pre-binding envelope fixture below.
    const ENV: &str = "http://example.org/env#";
    /// The function the envelope tests declare and call.
    const EX_PROBE: &str = "http://example.org/env#probe";

    /// Three subjects on one predicate with three DISTINCT objects, one subject a
    /// BLANK NODE.
    ///
    /// Distinct objects are the observing oracle: every assertion below reads the
    /// object a call answered, so a rewrite that widened the match answers a
    /// NEIGHBOUR's object rather than answering nothing, and the two cannot be
    /// confused. The blank subject is what makes the blank-node clause testable at
    /// all — the pre-bound value has to be a blank the dataset really holds, not one
    /// minted for the test.
    fn envelope_dataset() -> Arc<RdfDataset> {
        let mut b = RdfDatasetBuilder::new();
        let p = b.intern_iri(&format!("{ENV}p")).unwrap();
        let a = b.intern_iri(&format!("{ENV}a")).unwrap();
        let second = b.intern_iri(&format!("{ENV}b")).unwrap();
        let x = b.intern_iri(&format!("{ENV}x")).unwrap();
        let y = b.intern_iri(&format!("{ENV}y")).unwrap();
        let z = b.intern_iri(&format!("{ENV}z")).unwrap();
        let blank = b
            .intern_blank("bn", purrdf_core::BlankScope::DEFAULT)
            .unwrap();
        b.push_quad(a, p, x, None).unwrap();
        b.push_quad(second, p, y, None).unwrap();
        b.push_quad(blank, p, z, None).unwrap();
        b.freeze().expect("freeze")
    }

    /// Declare `ex:probe` with one parameter per name in `params` and `body`, then
    /// evaluate `SELECT ((ex:probe(args)) AS ?v) WHERE { outer }` over
    /// [`envelope_dataset`] and return what `?v` was bound to.
    ///
    /// `None` means the call produced NO VALUE, which is what an empty body result
    /// set becomes (SHACL-AF §5.2) — the observable the unsatisfiable-repeat case
    /// below turns on.
    fn probe(params: &[&str], body: &str, args: &str, outer: &str) -> Option<TermValue> {
        let declared: Vec<UserFnParam> = params.iter().map(|name| int_param(name)).collect();
        let required = declared.len();
        let mut registry = UserFunctionRegistry::default();
        registry.insert(
            EX_PROBE,
            UserFunction {
                params: declared,
                required,
                body: body_text(body),
                kind: UserFnBody::Select,
                return_constraint: TypeConstraint::default(),
            },
        );
        let ds = envelope_dataset();
        let query = format!("SELECT ((<{EX_PROBE}>({args})) AS ?v) WHERE {{ {outer} }}");
        let result = NativeSparqlEngine::new()
            .query_with_options_view(
                &ds,
                SparqlRequest {
                    query: &query,
                    base_iri: None,
                    substitutions: &[],
                },
                &QueryOptions {
                    functions: &BoundFunctionRegistry::bound_for_test(registry),
                    ..QueryOptions::EMPTY
                },
            )
            .expect("the envelope fixture's outer query evaluates");
        let SparqlResult::Solutions { rows, .. } = result else {
            panic!("expected solutions");
        };
        assert_eq!(rows.len(), 1, "the fixture yields exactly one outer row");
        rows[0][0].clone()
    }

    /// The integer a probe call answered.
    fn probe_count(params: &[&str], body: &str, args: &str) -> i64 {
        match probe(params, body, args, "") {
            Some(TermValue::Literal { lexical_form, .. }) => {
                lexical_form.parse().expect("an integer count")
            }
            other => panic!("expected an integer count, got {other:?}"),
        }
    }

    /// The IRI a probe call answered.
    fn probe_iri(value: Option<TermValue>) -> String {
        match value {
            Some(TermValue::Iri(iri)) => iri,
            other => panic!("expected an IRI, got {other:?}"),
        }
    }

    #[test]
    fn a_user_function_argument_reaches_an_optional_right_arm() {
        // `?s :p ?o OPTIONAL { ?s :p ?n }` with the argument :x is
        // `?s :p ?o OPTIONAL { ?s :p :x }` — the argument is one value at every depth,
        // as every pre-binding lane binds it: :a matches the arm, :b and the blank
        // subject are kept null-padded, so THREE rows. Reading ?n from the arm's data
        // and joining the argument afterwards would keep one.
        let count = probe_count(
            &["n"],
            &format!(
                "SELECT (COUNT(*) AS ?c) WHERE {{ ?s <{ENV}p> ?o OPTIONAL {{ ?s <{ENV}p> ?n }} }}"
            ),
            &format!("<{ENV}x>"),
        );
        assert_eq!(count, 3, "every left row survives the OPTIONAL");
    }

    #[test]
    fn a_user_function_argument_reaches_a_minus_right_arm() {
        // `?s :p ?o MINUS { ?s :p ?n }` with the argument :x is
        // `?s :p ?o MINUS { ?s :p :x }`: only :a has a compatible right row, so :b and
        // the blank subject survive — TWO. Reading ?n from the arm's data would remove
        // every row.
        let count = probe_count(
            &["n"],
            &format!(
                "SELECT (COUNT(*) AS ?c) WHERE {{ ?s <{ENV}p> ?o MINUS {{ ?s <{ENV}p> ?n }} }}"
            ),
            &format!("<{ENV}x>"),
        );
        assert_eq!(count, 2, "MINUS removes only :a");
    }

    #[test]
    fn a_user_function_argument_that_is_a_blank_node_is_never_pushed() {
        // A blank node in a query pattern is a NON-DISTINGUISHED VARIABLE (SPARQL
        // 1.2 §4.1.4), not a request to match one particular dataset blank, so
        // writing a pre-bound blank into a triple pattern would WIDEN the match to
        // every subject instead of narrowing it to the one. `term_pattern_from_ground`
        // refuses it and the `VALUES` seed binds it instead.
        //
        // The body sorts ASCENDING and the function returns the FIRST row, so the
        // two outcomes are different IRIs rather than different row counts: the
        // blank subject's object is :z (the LAST in sort order), and a pushed blank
        // would match all three subjects and answer :x.
        let body = format!("SELECT ?o WHERE {{ ?n <{ENV}p> ?o }} ORDER BY ?o");

        // The argument is read out of the dataset rather than spelled in the call,
        // because a blank node has no SPARQL surface syntax that denotes a
        // particular dataset blank.
        let blank_answer = probe(&["n"], &body, "?b", &format!("?b <{ENV}p> <{ENV}z>"));
        assert_eq!(
            probe_iri(blank_answer),
            format!("{ENV}z"),
            "a blank-node argument must be bound by the seed alone, matching only its \
             own subject; :x would mean it was written into the pattern as an \
             anonymous variable and matched everything"
        );

        // The neighbour, and the non-vacuity control: an IRI argument over the SAME
        // body IS pushed, and still answers its own subject's object. Without this
        // the test above is equally satisfied by a rewrite that pre-binds nothing at
        // all — :z is also what an unconstrained `ORDER BY ?o DESC` would give, and
        // more importantly "the blank is not pushed" and "nothing is ever pushed"
        // read identically from one row.
        let iri_answer = probe(&["n"], &body, &format!("<{ENV}a>"), "");
        assert_eq!(
            probe_iri(iri_answer),
            format!("{ENV}x"),
            "an IRI argument must still narrow the pattern to its own subject"
        );
    }

    #[test]
    fn a_user_function_argument_keeps_its_binding_for_an_inner_filter() {
        // Two UNION arms, each a BGP on ?n guarded by a FILTER that reads ?n.
        //
        // The arms are BELOW the core pattern the seed joins onto, so the seed's
        // binding is not in scope while they are evaluated. Writing the constant into
        // their triple patterns removes ?n from their schema, so each rewritten leaf
        // carries its own single-row `VALUES` restoring the column. Without that
        // restore both FILTERs would compare an UNBOUND ?n, the body would answer
        // nothing, and the call would have no value.
        let answer = probe(
            &["n"],
            &format!(
                "SELECT ?o WHERE {{ \
                 {{ ?n <{ENV}p> ?o FILTER(?n = <{ENV}a>) }} UNION \
                 {{ ?n <{ENV}p> ?o FILTER(?n = <{ENV}b>) }} }}"
            ),
            &format!("<{ENV}a>"),
            "",
        );
        assert_eq!(
            probe_iri(answer),
            format!("{ENV}x"),
            "the :a arm's guard holds and the :b arm's does not; NO VALUE would mean \
             the inner FILTERs saw ?n unbound, so a rewritten leaf lost its binding \
             instead of restoring it"
        );
    }

    // ── the repeated-variable fallback, at this call site ─────────────────────
    //
    // A function's parameters are pre-bound by NAME, and nothing above this stops a
    // declaration from naming one variable twice — a SHACL-AF declaration whose two
    // `sh:parameter`s carry the same local name reaches
    // [`eval_user_function`] as a probe list with a repeated `Variable`. That is the
    // one shape the combined single-row seed cannot represent (a `VALUES` row has
    // one cell per variable), so `apply_probes` keeps a per-variable path for it.
    // The pair below is that branch: the shape the combined seed cannot spell, and
    // its NEIGHBOUR, a repeat that IS satisfiable — because "the branch works" and
    // "the branch refuses everything" are indistinguishable from the first alone.

    #[test]
    fn a_user_function_repeating_a_parameter_name_incompatibly_has_no_value() {
        // Both parameters are `?n`, bound to :a AND to :b. Two single-row `Values`
        // joins binding one variable to two different terms are incompatible, so the
        // body's result set is empty — and an empty SELECT body is SHACL-AF's "no
        // value", not an error.
        let answer = probe(
            &["n", "n"],
            &format!("SELECT ?o WHERE {{ ?n <{ENV}p> ?o }}"),
            &format!("<{ENV}a>, <{ENV}b>"),
            "",
        );
        assert_eq!(
            answer, None,
            "binding one variable to two distinct terms is unsatisfiable, so the body \
             answers nothing and the call has no value; a bound ?v would mean one of \
             the two pre-bindings was dropped rather than joined"
        );
    }

    #[test]
    fn a_user_function_repeating_a_parameter_name_compatibly_still_answers() {
        // The neighbour: the SAME parameter name twice, to the SAME term. This still
        // takes the repeated-variable path — the branch looks at NAMES, not values —
        // and the two seeds are compatible, so the body answers :a's object.
        //
        // :x is the control that makes this able to fail for its stated reason: the
        // other two subjects' objects are :y and :z, so an answer of :x cannot have
        // come from a dropped pre-binding widening the match.
        let answer = probe(
            &["n", "n"],
            &format!("SELECT ?o WHERE {{ ?n <{ENV}p> ?o }}"),
            &format!("<{ENV}a>, <{ENV}a>"),
            "",
        );
        assert_eq!(
            probe_iri(answer),
            format!("{ENV}x"),
            "a parameter repeated to the SAME term is satisfiable, so the \
             repeated-variable path must still answer"
        );
    }

    /// A SELECT-bodied function `inc(?n) = ?n + 1` returns the projected value.
    #[test]
    fn select_body_returns_projected_value() {
        let mut registry = UserFunctionRegistry::default();
        registry.insert(
            EX_INC,
            UserFunction {
                params: vec![int_param("n")],
                required: 1,
                body: body_text("SELECT ((?n + 1) AS ?result) WHERE {}"),
                kind: UserFnBody::Select,
                return_constraint: TypeConstraint::default(),
            },
        );
        let ds = empty_dataset();
        let query = format!("SELECT ((<{EX_INC}>(41)) AS ?v) WHERE {{}}");
        let result = NativeSparqlEngine::new()
            .query_with_options_view(
                &ds,
                SparqlRequest {
                    query: &query,
                    base_iri: None,
                    substitutions: &[],
                },
                &QueryOptions {
                    functions: &BoundFunctionRegistry::bound_for_test(registry.clone()),
                    ..QueryOptions::EMPTY
                },
            )
            .expect("query");
        match result {
            SparqlResult::Solutions { rows, .. } => {
                let cell = rows[0][0].as_ref().expect("bound result");
                assert!(
                    matches!(cell, TermValue::Literal { lexical_form, .. } if lexical_form == "42"),
                    "expected 42, got {cell:?}"
                );
            }
            other => panic!("expected solutions, got {other:?}"),
        }
    }

    /// An ASK-bodied function returns an `xsd:boolean`.
    #[test]
    fn ask_body_returns_boolean() {
        let mut registry = UserFunctionRegistry::default();
        registry.insert(
            EX_EVEN,
            UserFunction {
                params: vec![int_param("n")],
                required: 1,
                body: body_text("ASK { FILTER(?n / 2 = FLOOR(?n / 2)) }"),
                kind: UserFnBody::Ask,
                return_constraint: TypeConstraint::default(),
            },
        );
        let ds = empty_dataset();
        let run = |arg: i32| -> String {
            let query = format!("SELECT ((<{EX_EVEN}>({arg})) AS ?v) WHERE {{}}");
            match NativeSparqlEngine::new()
                .query_with_options_view(
                    &ds,
                    SparqlRequest {
                        query: &query,
                        base_iri: None,
                        substitutions: &[],
                    },
                    &QueryOptions {
                        functions: &BoundFunctionRegistry::bound_for_test(registry.clone()),
                        ..QueryOptions::EMPTY
                    },
                )
                .expect("query")
            {
                SparqlResult::Solutions { rows, .. } => match rows[0][0].as_ref().expect("bound") {
                    TermValue::Literal { lexical_form, .. } => lexical_form.clone(),
                    other => panic!("expected literal, got {other:?}"),
                },
                other => panic!("expected solutions, got {other:?}"),
            }
        };
        assert_eq!(run(4), "true");
        assert_eq!(run(5), "false");
    }

    /// SHACL-AF Â§5.2/Â§9.5: a call missing a mandatory argument yields no result
    /// node. The body here ignores its parameter and always succeeds, so only the
    /// mandatory-argument guard (not an unbound `?n`) can suppress the value.
    #[test]
    fn unbound_mandatory_parameter_yields_no_value() {
        let mut registry = UserFunctionRegistry::default();
        registry.insert(
            EX_EVEN,
            UserFunction {
                params: vec![int_param("n")],
                required: 1,
                body: body_text("ASK {}"),
                kind: UserFnBody::Ask,
                return_constraint: TypeConstraint::default(),
            },
        );
        let ds = empty_dataset();
        // `?missing` is never bound, so the sole mandatory argument is unbound.
        let query = format!("SELECT ((<{EX_EVEN}>(?missing)) AS ?v) WHERE {{}}");
        let result = NativeSparqlEngine::new()
            .query_with_options_view(
                &ds,
                SparqlRequest {
                    query: &query,
                    base_iri: None,
                    substitutions: &[],
                },
                &QueryOptions {
                    functions: &BoundFunctionRegistry::bound_for_test(registry.clone()),
                    ..QueryOptions::EMPTY
                },
            )
            .expect("query");
        match result {
            SparqlResult::Solutions { rows, .. } => {
                assert!(
                    rows[0][0].is_none(),
                    "unbound mandatory argument must yield no value, got {:?}",
                    rows[0][0]
                );
            }
            other => panic!("expected solutions, got {other:?}"),
        }
    }

    /// A call with the wrong argument count is a hard [`EvalError::Function`].
    #[test]
    fn wrong_arity_is_a_hard_error() {
        let mut registry = UserFunctionRegistry::default();
        registry.insert(
            EX_INC,
            UserFunction {
                params: vec![int_param("n")],
                required: 1,
                body: body_text("SELECT ((?n + 1) AS ?result) WHERE {}"),
                kind: UserFnBody::Select,
                return_constraint: TypeConstraint::default(),
            },
        );
        let ds = empty_dataset();
        // Two arguments to a one-parameter function.
        let query = format!("SELECT ((<{EX_INC}>(1, 2)) AS ?v) WHERE {{}}");
        let err = NativeSparqlEngine::new()
            .query_with_options_view(
                &ds,
                SparqlRequest {
                    query: &query,
                    base_iri: None,
                    substitutions: &[],
                },
                &QueryOptions {
                    functions: &BoundFunctionRegistry::bound_for_test(registry.clone()),
                    ..QueryOptions::EMPTY
                },
            )
            .expect_err("arity mismatch must fail");
        assert!(
            err.to_string().contains("expects"),
            "expected arity error, got {err}"
        );
    }

    /// State minted in a function body is merged back into the parent context. Two
    /// calls of a RAND()-bodied function within ONE expression share the same
    /// `&mut EvalCtx` sequentially, so the merged-back rng_state advances and the
    /// two results differ (`= ` is false); without the merge-back they would
    /// replay the identical value and compare equal.
    #[test]
    fn function_body_state_is_merged_back() {
        let mut registry = UserFunctionRegistry::default();
        registry.insert(
            EX_INC,
            UserFunction {
                params: vec![],
                required: 0,
                body: body_text("SELECT (RAND() AS ?result) WHERE {}"),
                kind: UserFnBody::Select,
                return_constraint: TypeConstraint::default(),
            },
        );
        let ds = empty_dataset();
        let query = format!("SELECT ((<{EX_INC}>() = <{EX_INC}>()) AS ?eq) WHERE {{}}");
        let result = NativeSparqlEngine::new()
            .query_with_options_view(
                &ds,
                SparqlRequest {
                    query: &query,
                    base_iri: None,
                    substitutions: &[],
                },
                &QueryOptions {
                    functions: &BoundFunctionRegistry::bound_for_test(registry.clone()),
                    ..QueryOptions::EMPTY
                },
            )
            .expect("query");
        match result {
            SparqlResult::Solutions { rows, .. } => {
                let eq = rows[0][0].as_ref().expect("eq bound");
                assert!(
                    matches!(eq, TermValue::Literal { lexical_form, .. } if lexical_form == "false"),
                    "two RAND() calls sharing a merged context must differ (eq=false), got {eq:?}"
                );
            }
            other => panic!("expected solutions, got {other:?}"),
        }
    }

    /// Calling a function IRI that is neither a registered `sh:SPARQLFunction` nor
    /// an XSD constructor is a hard error, not a silent unbound.
    #[test]
    fn undefined_function_call_is_a_hard_error() {
        let registry = UserFunctionRegistry::default();
        let ds = empty_dataset();
        let query = "SELECT ((<http://example.org/ns#nope>(1)) AS ?v) WHERE {}".to_owned();
        let err = NativeSparqlEngine::new()
            .query_with_options_view(
                &ds,
                SparqlRequest {
                    query: &query,
                    base_iri: None,
                    substitutions: &[],
                },
                &QueryOptions {
                    functions: &BoundFunctionRegistry::bound_for_test(registry),
                    ..QueryOptions::EMPTY
                },
            )
            .expect_err("undefined function must fail");
        assert!(
            err.to_string().contains("custom SPARQL function"),
            "expected undefined-function error, got {err}"
        );
    }

    /// An argument violating a parameter's `sh:datatype` is a hard error.
    #[test]
    fn parameter_datatype_violation_is_a_hard_error() {
        let mut registry = UserFunctionRegistry::default();
        registry.insert(
            EX_INC,
            UserFunction {
                params: vec![UserFnParam {
                    var: "n".to_owned(),
                    constraint: TypeConstraint {
                        datatype: Some("http://www.w3.org/2001/XMLSchema#integer".to_owned()),
                        node_kind: None,
                    },
                }],
                required: 1,
                body: body_text("SELECT ((?n) AS ?result) WHERE {}"),
                kind: UserFnBody::Select,
                return_constraint: TypeConstraint::default(),
            },
        );
        let ds = empty_dataset();
        // The sole parameter requires xsd:integer; pass a string.
        let query = format!("SELECT ((<{EX_INC}>(\"hello\")) AS ?v) WHERE {{}}");
        let err = NativeSparqlEngine::new()
            .query_with_options_view(
                &ds,
                SparqlRequest {
                    query: &query,
                    base_iri: None,
                    substitutions: &[],
                },
                &QueryOptions {
                    functions: &BoundFunctionRegistry::bound_for_test(registry.clone()),
                    ..QueryOptions::EMPTY
                },
            )
            .expect_err("parameter datatype violation must fail");
        assert!(
            err.to_string().contains("datatype") || err.to_string().contains("parameter"),
            "expected parameter type error, got {err}"
        );
    }

    /// A SELECT body projecting more than one variable has no well-defined return
    /// value and is a hard error.
    #[test]
    fn multi_projection_select_body_is_a_hard_error() {
        let mut registry = UserFunctionRegistry::default();
        registry.insert(
            EX_INC,
            UserFunction {
                params: vec![int_param("n")],
                required: 1,
                body: body_text("SELECT ((?n + 1) AS ?a) ((?n + 2) AS ?b) WHERE {}"),
                kind: UserFnBody::Select,
                return_constraint: TypeConstraint::default(),
            },
        );
        let ds = empty_dataset();
        let query = format!("SELECT ((<{EX_INC}>(1)) AS ?v) WHERE {{}}");
        let err = NativeSparqlEngine::new()
            .query_with_options_view(
                &ds,
                SparqlRequest {
                    query: &query,
                    base_iri: None,
                    substitutions: &[],
                },
                &QueryOptions {
                    functions: &BoundFunctionRegistry::bound_for_test(registry.clone()),
                    ..QueryOptions::EMPTY
                },
            )
            .expect_err("multi-projection body must fail");
        assert!(
            err.to_string().contains("exactly one variable"),
            "expected projection-arity error, got {err}"
        );
    }

    /// A non-tail recursive function respects the default and removable ceiling
    /// while its deepest expression callback retains actual host stack safety.
    #[test]
    fn unbounded_recursion_fails_closed() {
        let mut registry = UserFunctionRegistry::default();
        let observed = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let callback = Arc::clone(&observed);
        registry.register_expr(
            EX_EXPR_COUNT,
            Arity::Exact(0),
            Arc::new(move |call| {
                callback.store(call.depth, std::sync::atomic::Ordering::Relaxed);
                Ok(Some(TermValue::typed_literal("0", XSD_INTEGER)))
            }),
        );
        registry.insert(
            EX_LOOP,
            UserFunction {
                params: vec![int_param("n")],
                required: 1,
                body: body_text(&format!("SELECT (IF(?n = 0, <{EX_EXPR_COUNT}>(), <{EX_LOOP}>(?n - 1) + 1) AS ?result) WHERE {{}}")),
                kind: UserFnBody::Select,
                return_constraint: TypeConstraint::default(),
            },
        );
        let ds = empty_dataset();
        let registry = BoundFunctionRegistry::bound_for_test(registry);
        let query = format!("SELECT ((<{EX_LOOP}>(9999)) AS ?v) WHERE {{}}");
        let engine = NativeSparqlEngine::new();
        let options = QueryOptions::EMPTY
            .with_functions(&registry)
            .with_focus_graph(Some(&ds));
        let err = engine
            .query_with_options_view(
                &ds,
                SparqlRequest {
                    query: &query,
                    base_iri: None,
                    substitutions: &[],
                },
                &options,
            )
            .expect_err("runaway recursion must fail");
        assert!(
            err.to_string().contains("recursion"),
            "expected recursion-bound error, got {err}"
        );
        assert_eq!(err.code, EvalError::FUNCTION_OPERATIONAL_CODE);
        assert_eq!(observed.load(std::sync::atomic::Ordering::Relaxed), 0);
        let result = engine
            .query_with_options_view(
                &ds,
                SparqlRequest {
                    query: &query,
                    base_iri: None,
                    substitutions: &[],
                },
                &options.without_udf_depth_limit(),
            )
            .expect("ten thousand heap frames on the default stack");
        let SparqlResult::Solutions { rows, .. } = result else {
            panic!("SELECT result");
        };
        assert!(
            matches!(rows[0][0].as_ref(), Some(TermValue::Literal { lexical_form, .. }) if lexical_form == "9999")
        );
        assert_eq!(observed.load(std::sync::atomic::Ordering::Relaxed), 10001);
    }

    #[test]
    fn a_user_function_bnode_allocation_preserves_parent_concrete_inputs() {
        let mut registry = UserFunctionRegistry::default();
        registry.insert(
            EX_INC,
            UserFunction {
                params: Vec::new(),
                required: 0,
                body: body_text("SELECT (BNODE() AS ?result) WHERE {}"),
                kind: UserFnBody::Select,
                return_constraint: TypeConstraint::default(),
            },
        );
        let registry = BoundFunctionRegistry::bound_for_test(registry);
        let (function, body) = registry.resolve(EX_INC).expect("BNODE function");
        let dataset = empty_dataset();
        for prefix in [None, Some("caller_")] {
            let occupied = TermValue::Blank {
                label: format!("{}bnode1", prefix.unwrap_or_default()),
                scope: purrdf_core::BlankScope::DEFAULT,
            };
            for input in [
                occupied.clone(),
                TermValue::Triple {
                    s: TermValue::Iri(format!("{ENV}s")).into(),
                    p: TermValue::Iri(format!("{ENV}p")).into(),
                    o: occupied.clone().into(),
                },
                TermValue::Literal {
                    lexical_form: format!("[_:{}bnode1]", prefix.unwrap_or_default()),
                    datatype: purrdf_cdt::CDT_LIST.into(),
                    language: None,
                    direction: None,
                },
            ] {
                let mut ctx = EvalCtx::new(&*dataset);
                if let Some(prefix) = prefix {
                    ctx = ctx.with_bnode_mint_prefix(prefix).expect("caller prefix");
                }
                ctx.scratch.intern(&*dataset, input);
                let result = eval_user_function(function, body, EX_INC, &[], &mut ctx)
                    .expect("fresh UDF allocation")
                    .expect("one result");
                assert_ne!(
                    result, occupied,
                    "fresh child scratch retains parent input ownership"
                );
                assert_eq!(
                    result,
                    TermValue::Blank {
                        label: format!("{}bnode2", prefix.unwrap_or_default()),
                        scope: purrdf_core::BlankScope::DEFAULT,
                    }
                );
            }
        }
    }

    #[test]
    fn user_function_reservation_copies_and_later_parent_growth_each_charge_scratch() {
        let mut registry = UserFunctionRegistry::default();
        registry.insert(
            EX_INC,
            UserFunction {
                params: Vec::new(),
                required: 0,
                body: body_text("SELECT (BNODE() AS ?result) WHERE {}"),
                kind: UserFnBody::Select,
                return_constraint: TypeConstraint::default(),
            },
        );
        let registry = BoundFunctionRegistry::bound_for_test(registry);
        let dataset = empty_dataset();
        let engine = NativeSparqlEngine::new();
        let noise = "x".repeat(1024);
        let bindings =
            format!("BIND(CONCAT(\"{noise}\", \"y\") AS ?noise) BIND(BNODE() AS ?parent)");
        let baseline = format!("SELECT * WHERE {{ {bindings} }}");
        let query = format!(
            "SELECT * WHERE {{ {bindings} BIND(<{EX_INC}>() AS ?first) \
             BIND(<{EX_INC}>() AS ?second) }}"
        );
        let run = |text: &str, governors: &QueryGovernors| {
            engine
                .query_governed(
                    &dataset,
                    SparqlRequest {
                        query: text,
                        base_iri: None,
                        substitutions: &[],
                    },
                    &QueryOptions {
                        functions: &registry,
                        ..QueryOptions::EMPTY
                    },
                    governors,
                )
                .expect("a scratch trip is an outcome, not a function error")
        };
        let baseline = run(&baseline, &QueryGovernors::METERED);
        let parent_bytes = baseline
            .evidence()
            .consumed
            .get(ResourceDimension::ScratchBytes);
        assert!(
            parent_bytes > 418,
            "parent consumption exceeds either child's arena"
        );
        let measured = run(&query, &QueryGovernors::METERED);
        let required = measured
            .evidence()
            .consumed
            .get(ResourceDimension::ScratchBytes);
        // Labels bnode1/bnode2/bnode3 each cost 6 + 32 bytes. The first child
        // copies one label (38), mints a label/value (76), and returns a value
        // retained by the parent (76). The second copies two labels (76),
        // mints 76, and returns another parent value (76): 190 + 228 = 418.
        assert_eq!(required, parent_bytes + 418);
        for limit in [required - 1, required, required + 1] {
            let outcome = run(
                &query,
                &QueryGovernors::UNBOUNDED.with_max_scratch_bytes(limit),
            );
            if limit < required {
                assert!(matches!(
                    outcome.tripped(),
                    Some(TrippedGovernor::Budget {
                        dimension: ResourceDimension::ScratchBytes,
                        limit: observed,
                        consumed,
                    }) if observed == limit && consumed > limit
                ));
            } else {
                let GovernedOutcome::Complete {
                    result:
                        SparqlResult::Solutions {
                            variables, rows, ..
                        },
                    ..
                } = outcome
                else {
                    panic!("inclusive budget admits the UDF and parent output");
                };
                assert_eq!(rows.len(), 1);
                let blanks: BTreeSet<_> = ["parent", "first", "second"]
                    .map(|name| {
                        let column = variables
                            .iter()
                            .position(|variable| variable == name)
                            .expect("projected blank");
                        let mut bytes = Vec::new();
                        rows[0][column]
                            .as_ref()
                            .expect("a bound blank")
                            .canonical_bytes(&mut bytes);
                        bytes
                    })
                    .into_iter()
                    .collect();
                assert_eq!(blanks.len(), 3, "each allocation has a distinct identity");
            }
        }
    }

    #[test]
    fn fuel_exhaustion_at_the_invocation_boundary_is_an_expression_trip() {
        let mut registry = UserFunctionRegistry::default();
        registry.insert(
            EX_INC,
            UserFunction {
                params: Vec::new(),
                required: 0,
                body: body_text("SELECT (1 AS ?result) WHERE {}"),
                kind: UserFnBody::Select,
                return_constraint: TypeConstraint::default(),
            },
        );
        // Bound through the production path, so the body this test evaluates is the
        // body a real declaration would have produced rather than one hand-built
        // from algebra the loader can never emit.
        let registry = BoundFunctionRegistry::bound_for_test(registry);
        let (function, body) = registry.resolve(EX_INC).expect("the fixture is registered");
        let dataset = empty_dataset();
        let governors = QueryGovernors::UNBOUNDED.with_fuel(0);
        let state = Arc::new(GovernorState::new(&governors));
        let mut ctx = EvalCtx::new(&*dataset).with_governors(Arc::clone(&state));

        let value = eval_user_function(function, body, EX_INC, &[], &mut ctx)
            .expect("a governor trip is not a function error");
        assert_eq!(value, None, "the refused body produces no expression value");
        let expected = TrippedGovernor::Budget {
            dimension: ResourceDimension::Fuel,
            limit: 0,
            consumed: 1,
        };
        assert_eq!(state.evidence().tripped, Some(expected));
        assert_eq!(ctx.expression_barrier.observed(), Some(expected));
    }

    #[test]
    fn governed_recursion_depth_is_typed_exhaustion_not_a_function_error() {
        let mut registry = UserFunctionRegistry::default();
        registry.insert(
            EX_LOOP,
            UserFunction {
                params: vec![int_param("n")],
                required: 1,
                body: body_text(&format!("SELECT ((<{EX_LOOP}>(?n)) AS ?result) WHERE {{}}")),
                kind: UserFnBody::Select,
                return_constraint: TypeConstraint::default(),
            },
        );
        let dataset = empty_dataset();
        let query = format!("SELECT ((<{EX_LOOP}>(1)) AS ?v) WHERE {{}}");
        let state = Arc::new(GovernorState::new(&QueryGovernors::METERED));
        let outcome = NativeSparqlEngine::new()
            .query_governed_in_operation(
                &*dataset,
                SparqlRequest {
                    query: &query,
                    base_iri: None,
                    substitutions: &[],
                },
                &QueryOptions {
                    functions: &BoundFunctionRegistry::bound_for_test(registry.clone()),
                    ..QueryOptions::EMPTY
                },
                &state,
            )
            .expect("a governed recursion ceiling is an outcome");

        let GovernedOutcome::BudgetExhausted(exhausted) = outcome else {
            panic!("the fixed recursion ceiling must stop this call");
        };
        assert_eq!(
            exhausted.tripped,
            TrippedGovernor::Budget {
                dimension: ResourceDimension::UdfDepth,
                limit: crate::eval::DEFAULT_UDF_DEPTH,
                consumed: crate::eval::DEFAULT_UDF_DEPTH + 1,
            }
        );
        let PartialAnswers::Unknown(barrier) = exhausted.partial else {
            panic!("a function expression stopped before its value was knowable");
        };
        assert_eq!(barrier.operator(), "Extend");
    }

    /// `sh:returnType` is informational (SHACL-AF Â§5.3) and MAY be a class IRI, so
    /// it is NOT enforced at runtime: a function returning an IRI is accepted even
    /// when its declared return type is a class rather than a literal datatype.
    /// (The pre-fix code enforced it as a datatype and wrongly hard-failed this.)
    #[test]
    fn return_type_is_informational_not_enforced() {
        let mut registry = UserFunctionRegistry::default();
        registry.insert(
            EX_INC,
            UserFunction {
                params: vec![int_param("n")],
                required: 1,
                // Returns an IRI; declared return type is a class (rdfs:Resource).
                body: body_text("SELECT (<http://example.org/ns#thing> AS ?result) WHERE {}"),
                kind: UserFnBody::Select,
                return_constraint: TypeConstraint {
                    datatype: Some("http://www.w3.org/2000/01/rdf-schema#Resource".to_owned()),
                    node_kind: None,
                },
            },
        );
        let ds = empty_dataset();
        let query = format!("SELECT ((<{EX_INC}>(1)) AS ?v) WHERE {{}}");
        let result = NativeSparqlEngine::new()
            .query_with_options_view(
                &ds,
                SparqlRequest {
                    query: &query,
                    base_iri: None,
                    substitutions: &[],
                },
                &QueryOptions {
                    functions: &BoundFunctionRegistry::bound_for_test(registry.clone()),
                    ..QueryOptions::EMPTY
                },
            )
            .expect("class-typed return must be accepted, not rejected");
        match result {
            SparqlResult::Solutions { rows, .. } => {
                assert!(
                    rows[0][0].is_some(),
                    "class-typed IRI return must be accepted and returned, got {:?}",
                    rows[0][0]
                );
            }
            other => panic!("expected solutions, got {other:?}"),
        }
    }

    /// A registered native `Stable` closure is invoked from a SELECT projection
    /// and its return value is interned and reported like any other.
    #[test]
    fn native_function_returns_value() {
        let mut registry = UserFunctionRegistry::default();
        registry.register_native(
            EX_NATIVE_INC,
            Arity::Exact(1),
            Volatility::Stable,
            inc_native_body(),
        );
        let ds = empty_dataset();
        let query = format!("SELECT ((<{EX_NATIVE_INC}>(41)) AS ?v) WHERE {{}}");
        let result = NativeSparqlEngine::new()
            .query_with_options_view(
                &ds,
                SparqlRequest {
                    query: &query,
                    base_iri: None,
                    substitutions: &[],
                },
                &QueryOptions {
                    functions: &BoundFunctionRegistry::bound_for_test(registry.clone()),
                    ..QueryOptions::EMPTY
                },
            )
            .expect("query");
        match result {
            SparqlResult::Solutions { rows, .. } => {
                let cell = rows[0][0].as_ref().expect("bound result");
                assert!(
                    matches!(cell, TermValue::Literal { lexical_form, .. } if lexical_form == "42"),
                    "expected 42, got {cell:?}"
                );
            }
            other => panic!("expected solutions, got {other:?}"),
        }
    }

    /// A dataset-aware function is handed the graph the query is running over, and
    /// can answer FROM it â the capability that distinguishes it from the native
    /// kind, which sees only argument values.
    #[test]
    fn expr_function_receives_the_query_s_focus_graph() {
        let mut registry = UserFunctionRegistry::default();
        registry.register_expr(
            EX_EXPR_COUNT,
            Arity::Exact(0),
            Arc::new(|call: &ExprFnCall<'_>| {
                // Answer the graph's own size, which is only knowable from the graph.
                let count = call.focus_graph.quads().count();
                Ok(Some(TermValue::typed_literal(
                    count.to_string(),
                    XSD_INTEGER,
                )))
            }),
        );
        let ds = dataset_with_two_triples();
        let query = format!("SELECT ((<{EX_EXPR_COUNT}>()) AS ?v) WHERE {{}}");
        let result = NativeSparqlEngine::new()
            .query_with_options_view(
                &ds,
                SparqlRequest {
                    query: &query,
                    base_iri: None,
                    substitutions: &[],
                },
                &QueryOptions {
                    functions: &BoundFunctionRegistry::bound_for_test(registry.clone()),
                    focus_graph: Some(&ds),
                    ..QueryOptions::EMPTY
                },
            )
            .expect("query");
        match result {
            SparqlResult::Solutions { rows, .. } => {
                let cell = rows[0][0].as_ref().expect("bound result");
                assert!(
                    matches!(cell, TermValue::Literal { lexical_form, .. } if lexical_form == "2"),
                    "the closure read the supplied focus graph, got {cell:?}"
                );
            }
            other => panic!("expected solutions, got {other:?}"),
        }
    }

    /// Calling a dataset-aware function with no focus graph supplied is a hard
    /// error, never an unbound value.
    ///
    /// An unbound result is SPARQL's "this expression errored", and using it here
    /// would make "the function was never evaluated" indistinguishable from "the
    /// function looked and found nothing".
    #[test]
    fn expr_function_without_a_focus_graph_is_a_hard_error() {
        let mut registry = UserFunctionRegistry::default();
        registry.register_expr(
            EX_EXPR_COUNT,
            Arity::Exact(0),
            Arc::new(|_call: &ExprFnCall<'_>| {
                panic!("the body must never run without a focus graph")
            }),
        );
        let ds = empty_dataset();
        let query = format!("SELECT ((<{EX_EXPR_COUNT}>()) AS ?v) WHERE {{}}");
        let err = NativeSparqlEngine::new()
            .query_with_options_view(
                &ds,
                SparqlRequest {
                    query: &query,
                    base_iri: None,
                    substitutions: &[],
                },
                &QueryOptions {
                    functions: &BoundFunctionRegistry::bound_for_test(registry.clone()),
                    ..QueryOptions::EMPTY
                },
            )
            .expect_err("a call with no focus graph must be refused");
        assert!(err.to_string().contains("focus graph"), "got: {err}");
    }

    /// The call depth seeded on the query reaches the callee, and the ceiling is
    /// enforced before the body runs â so a callee that re-enters the evaluator with
    /// its own depth cannot recurse without bound.
    #[test]
    fn expr_function_depth_is_seeded_and_bounded() {
        let mut registry = UserFunctionRegistry::default();
        registry.register_expr(
            EX_EXPR_COUNT,
            Arity::Exact(0),
            Arc::new(|call: &ExprFnCall<'_>| {
                Ok(Some(TermValue::typed_literal(
                    call.depth.to_string(),
                    XSD_INTEGER,
                )))
            }),
        );
        let ds = empty_dataset();
        let query = format!("SELECT ((<{EX_EXPR_COUNT}>()) AS ?v) WHERE {{}}");
        let run = |call_depth: u32| {
            NativeSparqlEngine::new().query_with_options_view(
                &ds,
                SparqlRequest {
                    query: &query,
                    base_iri: None,
                    substitutions: &[],
                },
                &QueryOptions {
                    functions: &BoundFunctionRegistry::bound_for_test(registry.clone()),
                    focus_graph: Some(&ds),
                    call_depth,
                    ..QueryOptions::EMPTY
                },
            )
        };
        match run(7).expect("query") {
            SparqlResult::Solutions { rows, .. } => {
                let cell = rows[0][0].as_ref().expect("bound result");
                assert!(
                    matches!(cell, TermValue::Literal { lexical_form, .. } if lexical_form == "8"),
                    "the seeded depth travels into the call, got {cell:?}"
                );
            }
            other => panic!("expected solutions, got {other:?}"),
        }
        let err = run(u32::try_from(crate::eval::DEFAULT_UDF_DEPTH).unwrap())
            .expect_err("the ceiling must be enforced");
        assert!(err.to_string().contains("depth bound"), "got: {err}");
        assert_eq!(err.code, EvalError::FUNCTION_OPERATIONAL_CODE);
    }

    /// One IRI cannot be two function kinds at once: registering an
    /// expression-bodied function over a SPARQL-bodied one panics at registration
    /// rather than silently shadowing it.
    #[test]
    #[should_panic(expected = "already registered as a SPARQL-bodied function")]
    fn expr_function_collides_with_a_sparql_bodied_iri() {
        let mut registry = UserFunctionRegistry::default();
        registry.insert(EX_INC, select_body_function());
        registry.register_expr(
            EX_INC,
            Arity::Exact(0),
            Arc::new(|_call: &ExprFnCall<'_>| Ok(None)),
        );
    }

    /// A native closure answering `xsd:boolean` `true` for an even argument and
    /// raising a SPARQL expression error (`Ok(None)`) for an odd one.
    ///
    /// The odd case is a *domain* refusal â the argument is a perfectly good
    /// integer the function has no answer for â which is precisely the shape
    /// [`NativeFnBody`] reserves `Ok(None)` for.
    fn even_only_native_body() -> NativeFnBody {
        Arc::new(|args: &[&TermValue]| {
            let TermValue::Literal { lexical_form, .. } = args[0] else {
                return Ok(None);
            };
            let Ok(n) = lexical_form.parse::<i64>() else {
                return Ok(None);
            };
            if n % 2 == 0 {
                Ok(Some(TermValue::typed_literal("true", XSD_BOOLEAN)))
            } else {
                Ok(None)
            }
        })
    }

    /// A registry holding [`even_only_native_body`] at [`EX_NATIVE_EVEN`].
    fn even_only_registry() -> UserFunctionRegistry {
        let mut registry = UserFunctionRegistry::default();
        registry.register_native(
            EX_NATIVE_EVEN,
            Arity::Exact(1),
            Volatility::Stable,
            even_only_native_body(),
        );
        registry
    }

    /// A native closure's `Ok(None)` inside a `FILTER` **drops that solution** and
    /// leaves every other one alone.
    ///
    /// SPARQL 1.1 Â§17: "FILTERs eliminate any solutions that, when substituted into
    /// the expression, either result in an effective boolean value of false or
    /// produce an error." A seam that had to spell this refusal as `Err` would fail
    /// the whole query on the first odd row, answering nothing.
    #[test]
    fn native_expression_error_in_a_filter_drops_only_that_solution() {
        let registry = even_only_registry();
        let ds = scored_dataset(4);
        let query = format!(
            "SELECT ?s WHERE {{ ?s <{EX_VAL}> ?v . FILTER(<{EX_NATIVE_EVEN}>(?v)) }} ORDER BY ?s"
        );
        assert_eq!(
            run_subject_rows(&ds, &query, &registry),
            vec![
                format!("{EX_SUBJECT_PREFIX}2"),
                format!("{EX_SUBJECT_PREFIX}4"),
            ],
            "the two even rows survive; the two odd ones raise an expression error and are \
             eliminated, and the query still answers"
        );

        // The neighbouring case: without the predicate every row is present, so the
        // two absences above are the FILTER's doing rather than a broken scan.
        let unfiltered = format!("SELECT ?s WHERE {{ ?s <{EX_VAL}> ?v }} ORDER BY ?s");
        assert_eq!(
            run_subject_rows(&ds, &unfiltered, &registry).len(),
            4,
            "all four subjects are in the dataset"
        );
    }

    /// The same `Ok(None)`, in a `BIND`, **leaves the variable unbound** and keeps
    /// the row â the other of the two outcomes one signal has to be able to produce.
    ///
    /// SPARQL 1.1 Â§10: "If the evaluation of the expression produces an error, the
    /// variable remains unbound for that solution but the query evaluation
    /// continues"; algebra Â§18.5, `Extend(Î¼, var, expr) = Î¼ if var not in dom(Î¼) and
    /// expr(Î¼) is an error`. The host closure does not and cannot know which of the
    /// two contexts it was called from, which is exactly why the decision belongs to
    /// the evaluator and the body reports only that it has no value.
    #[test]
    fn native_expression_error_in_a_bind_leaves_the_variable_unbound() {
        let registry = even_only_registry();
        let ds = scored_dataset(4);
        let query = format!(
            "SELECT ?v ?e WHERE {{ ?s <{EX_VAL}> ?v . BIND(<{EX_NATIVE_EVEN}>(?v) AS ?e) }} \
             ORDER BY ?v"
        );
        let result = NativeSparqlEngine::new()
            .query_with_options_view(
                &ds,
                SparqlRequest {
                    query: &query,
                    base_iri: None,
                    substitutions: &[],
                },
                &QueryOptions {
                    functions: &BoundFunctionRegistry::bound_for_test(registry),
                    ..QueryOptions::EMPTY
                },
            )
            .expect("an expression error in a BIND must not fail the query");
        let SparqlResult::Solutions { rows, .. } = result else {
            panic!("expected solutions, got {result:?}")
        };
        let observed: Vec<(String, Option<String>)> = rows
            .into_iter()
            .map(|row| {
                let mut cells = row.into_iter();
                let value = match cells.next().flatten() {
                    Some(TermValue::Literal { lexical_form, .. }) => lexical_form,
                    other => panic!("?v must be a bound literal, got {other:?}"),
                };
                let flag = cells.next().flatten().map(|term| match term {
                    TermValue::Literal { lexical_form, .. } => lexical_form,
                    other => panic!("?e must be a literal when bound, got {other:?}"),
                });
                (value, flag)
            })
            .collect();
        assert_eq!(
            observed,
            vec![
                ("1".to_owned(), None),
                ("2".to_owned(), Some("true".to_owned())),
                ("3".to_owned(), None),
                ("4".to_owned(), Some("true".to_owned())),
            ],
            "all four rows survive the BIND and only the odd ones' ?e is unbound â the same \
             signal that emptied two rows out of the FILTER above"
        );
    }

    /// A native closure's own `Err` return is a hard query failure, rendered
    /// through the generalized (no-longer-SHACL-AF-only) `Function` error text.
    ///
    /// The counterweight to the two tests above: softening the domain refusal must
    /// not soften this. `Err` is what a host reaches for when no per-solution answer
    /// would be honest, and it still aborts.
    #[test]
    fn native_function_error_is_a_hard_error() {
        let mut registry = UserFunctionRegistry::default();
        registry.register_native(
            EX_NATIVE_ERR,
            Arity::Exact(1),
            Volatility::Stable,
            Arc::new(|_args: &[&TermValue]| Err(EvalError::function("boom"))),
        );
        let ds = empty_dataset();
        let query = format!("SELECT ((<{EX_NATIVE_ERR}>(1)) AS ?v) WHERE {{}}");
        let err = NativeSparqlEngine::new()
            .query_with_options_view(
                &ds,
                SparqlRequest {
                    query: &query,
                    base_iri: None,
                    substitutions: &[],
                },
                &QueryOptions {
                    functions: &BoundFunctionRegistry::bound_for_test(registry.clone()),
                    ..QueryOptions::EMPTY
                },
            )
            .expect_err("closure error must fail the query");
        assert!(
            err.to_string().contains("host function error"),
            "expected generalized 'host function error' text, got {err}"
        );
        assert!(
            err.to_string().contains("boom"),
            "expected the closure's own message to propagate, got {err}"
        );
        assert_eq!(err.code, EvalError::FUNCTION_OPERATIONAL_CODE);
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn native_and_expression_bodies_preserve_returned_failure_identity() {
        use purrdf_core::xsd_regex::xpath::{Error, Resource};

        let ds = empty_dataset();
        let query = format!("SELECT (<{EX_NATIVE_ERR}>() AS ?v) WHERE {{}}");
        for (expected, code) in [
            (
                EvalError::function("opaque host refusal"),
                EvalError::FUNCTION_OPERATIONAL_CODE,
            ),
            (
                EvalError::source_read("source refused"),
                "native-sparql-source-read",
            ),
            (
                EvalError::XPathRegex(Error::Allocation {
                    resource: Resource::MatchSlots,
                    units: 1,
                }),
                Resource::MatchSlots.code(),
            ),
        ] {
            for expression_body in [false, true] {
                let mut registry = UserFunctionRegistry::default();
                let body_error = expected.clone();
                if expression_body {
                    registry.register_expr(
                        EX_NATIVE_ERR,
                        Arity::Exact(0),
                        Arc::new(move |_call: &ExprFnCall<'_>| Err(body_error.clone())),
                    );
                } else {
                    registry.register_native(
                        EX_NATIVE_ERR,
                        Arity::Exact(0),
                        Volatility::Stable,
                        Arc::new(move |_args: &[&TermValue]| Err(body_error.clone())),
                    );
                }
                let functions = BoundFunctionRegistry::bound_for_test(registry);
                let error = NativeSparqlEngine::new()
                    .query_with_options_view(
                        &ds,
                        SparqlRequest {
                            query: &query,
                            base_iri: None,
                            substitutions: &[],
                        },
                        &QueryOptions {
                            functions: &functions,
                            focus_graph: Some(&ds),
                            ..QueryOptions::EMPTY
                        },
                    )
                    .expect_err("host refusal aborts the query");
                assert_eq!(error.code, code, "expression body: {expression_body}");
                assert_eq!(error.message, expected.to_string());
            }
        }
    }

    /// A panic inside a native closure is caught and converted to a clean,
    /// deterministic [`EvalError::FunctionOperational`] â the query fails cleanly rather than
    /// aborting the test process.
    #[test]
    fn native_function_panic_is_a_clean_error() {
        // Suppress the default panic-hook stderr dump for this *expected*,
        // caught panic so test output stays clean (mirrors
        // crates/rdf/tests/rdfc_w3c.rs and crates/shapes/tests/w3c_conformance.rs).
        let default_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));

        let mut registry = UserFunctionRegistry::default();
        registry.register_native(
            EX_NATIVE_PANIC,
            Arity::Exact(1),
            Volatility::Stable,
            Arc::new(|_args: &[&TermValue]| panic!("native closure exploded")),
        );
        let ds = empty_dataset();
        let query = format!("SELECT ((<{EX_NATIVE_PANIC}>(1)) AS ?v) WHERE {{}}");
        let err = NativeSparqlEngine::new()
            .query_with_options_view(
                &ds,
                SparqlRequest {
                    query: &query,
                    base_iri: None,
                    substitutions: &[],
                },
                &QueryOptions {
                    functions: &BoundFunctionRegistry::bound_for_test(registry.clone()),
                    ..QueryOptions::EMPTY
                },
            )
            .expect_err("a panicking closure must fail the query, not abort it");

        std::panic::set_hook(default_hook);

        assert_eq!(err.code, EvalError::FUNCTION_OPERATIONAL_CODE);
        assert!(
            err.to_string().contains("panicked"),
            "expected a clean 'panicked' error, got {err}"
        );
        // The panic payload is deliberately NOT interpolated (deterministic across
        // pool workers), so the closure's own message must not leak into the error.
        assert!(
            !err.to_string().contains("exploded"),
            "panic payload must not leak into the deterministic error message, got {err}"
        );
    }

    /// A call whose argument count does not match the declared [`Arity`] is a hard
    /// error, checked before the closure ever runs.
    #[test]
    fn native_function_wrong_arity_is_a_hard_error() {
        let mut registry = UserFunctionRegistry::default();
        registry.register_native(
            EX_NATIVE_ARITY,
            Arity::Exact(1),
            Volatility::Stable,
            inc_native_body(),
        );
        let ds = empty_dataset();
        // Two arguments to a one-argument native function.
        let query = format!("SELECT ((<{EX_NATIVE_ARITY}>(1, 2)) AS ?v) WHERE {{}}");
        let err = NativeSparqlEngine::new()
            .query_with_options_view(
                &ds,
                SparqlRequest {
                    query: &query,
                    base_iri: None,
                    substitutions: &[],
                },
                &QueryOptions {
                    functions: &BoundFunctionRegistry::bound_for_test(registry.clone()),
                    ..QueryOptions::EMPTY
                },
            )
            .expect_err("arity mismatch must fail");
        assert_eq!(err.code, "native-sparql-query-eval");
        assert!(
            err.to_string().contains("expects"),
            "expected arity error, got {err}"
        );
    }

    /// An unbound argument yields no result node rather than reaching the closure
    /// (a native function declares no per-parameter optionality).
    #[test]
    fn native_function_unbound_argument_yields_no_value() {
        let mut registry = UserFunctionRegistry::default();
        registry.register_native(
            EX_NATIVE_UNBOUND,
            Arity::Exact(1),
            Volatility::Stable,
            Arc::new(|_args: &[&TermValue]| {
                panic!("must not be invoked when an argument is unbound")
            }),
        );
        let ds = empty_dataset();
        // `?missing` is never bound.
        let query = format!("SELECT ((<{EX_NATIVE_UNBOUND}>(?missing)) AS ?v) WHERE {{}}");
        let result = NativeSparqlEngine::new()
            .query_with_options_view(
                &ds,
                SparqlRequest {
                    query: &query,
                    base_iri: None,
                    substitutions: &[],
                },
                &QueryOptions {
                    functions: &BoundFunctionRegistry::bound_for_test(registry.clone()),
                    ..QueryOptions::EMPTY
                },
            )
            .expect("query");
        match result {
            SparqlResult::Solutions { rows, .. } => {
                assert!(
                    rows[0][0].is_none(),
                    "unbound argument must yield no value, got {:?}",
                    rows[0][0]
                );
            }
            other => panic!("expected solutions, got {other:?}"),
        }
    }

    /// Registering a native function under an IRI already held by a SPARQL-bodied
    /// function is a hard panic (cross-kind collision guard).
    #[test]
    #[should_panic(expected = "already registered as a SPARQL-bodied function")]
    fn register_native_collision_with_sparql_bodied_panics() {
        let mut registry = UserFunctionRegistry::default();
        registry.insert(
            EX_NATIVE_COLLIDE,
            UserFunction {
                params: vec![int_param("n")],
                required: 1,
                body: body_text("SELECT ((?n) AS ?result) WHERE {}"),
                kind: UserFnBody::Select,
                return_constraint: TypeConstraint::default(),
            },
        );
        registry.register_native(
            EX_NATIVE_COLLIDE,
            Arity::Exact(1),
            Volatility::Stable,
            inc_native_body(),
        );
    }

    /// The reverse collision: registering a SPARQL-bodied function under an IRI
    /// already held by a native function is likewise a hard panic.
    #[test]
    #[should_panic(expected = "already registered as a native function")]
    fn insert_collision_with_native_panics() {
        let mut registry = UserFunctionRegistry::default();
        registry.register_native(
            EX_NATIVE_COLLIDE,
            Arity::Exact(1),
            Volatility::Stable,
            inc_native_body(),
        );
        registry.insert(
            EX_NATIVE_COLLIDE,
            UserFunction {
                params: vec![int_param("n")],
                required: 1,
                body: body_text("SELECT ((?n) AS ?result) WHERE {}"),
                kind: UserFnBody::Select,
                return_constraint: TypeConstraint::default(),
            },
        );
    }

    /// A SPARQL-bodied function and a native function registered under distinct
    /// IRIs coexist in one registry: each resolves through its own path and a
    /// single query using both gets the correct result from each.
    #[test]
    fn native_and_sparql_bodied_coexist() {
        let mut registry = UserFunctionRegistry::default();
        registry.insert(
            EX_SPARQL_ONLY,
            UserFunction {
                params: vec![int_param("n")],
                required: 1,
                body: body_text("SELECT ((?n + 1) AS ?result) WHERE {}"),
                kind: UserFnBody::Select,
                return_constraint: TypeConstraint::default(),
            },
        );
        registry.register_native(
            EX_NATIVE_ONLY,
            Arity::Exact(1),
            Volatility::Stable,
            inc_native_body(),
        );
        assert_eq!(registry.len(), 2);

        let ds = empty_dataset();
        let query = format!(
            "SELECT ((<{EX_SPARQL_ONLY}>(1)) AS ?a) ((<{EX_NATIVE_ONLY}>(1)) AS ?b) WHERE {{}}"
        );
        let result = NativeSparqlEngine::new()
            .query_with_options_view(
                &ds,
                SparqlRequest {
                    query: &query,
                    base_iri: None,
                    substitutions: &[],
                },
                &QueryOptions {
                    functions: &BoundFunctionRegistry::bound_for_test(registry.clone()),
                    ..QueryOptions::EMPTY
                },
            )
            .expect("query");
        match result {
            SparqlResult::Solutions { rows, .. } => {
                let a = rows[0][0].as_ref().expect("sparql-bodied result bound");
                let b = rows[0][1].as_ref().expect("native result bound");
                assert!(
                    matches!(a, TermValue::Literal { lexical_form, .. } if lexical_form == "2"),
                    "expected SPARQL-bodied result 2, got {a:?}"
                );
                assert!(
                    matches!(b, TermValue::Literal { lexical_form, .. } if lexical_form == "2"),
                    "expected native result 2, got {b:?}"
                );
            }
            other => panic!("expected solutions, got {other:?}"),
        }
    }

    // ââ engine-level push-down determinism ââââââââââââââââââââââââââââââââââ

    /// `FILTER(<score>(?v) > 0.5)` over a `Stable` native scorer returns exactly
    /// the subjects whose score exceeds the threshold â the native call is
    /// correctly pushed down into the FILTER predicate.
    #[test]
    fn native_score_in_filter_pushes_down() {
        const N: usize = 20;
        let mut registry = UserFunctionRegistry::default();
        registry.register_native(
            EX_SCORE,
            Arity::Exact(1),
            Volatility::Stable,
            ratio_score_native_body(N as f64),
        );
        let ds = scored_dataset(N);
        let query =
            format!("SELECT ?s WHERE {{ ?s <{EX_VAL}> ?v . FILTER(<{EX_SCORE}>(?v) > 0.5) }}");

        let got = run_subject_set(&ds, &query, &registry);
        // score(v) = v / 20 > 0.5  <=>  v > 10.
        let expected: BTreeSet<String> = (11..=N)
            .map(|i| format!("{EX_SUBJECT_PREFIX}{i}"))
            .collect();
        assert_eq!(
            got, expected,
            "FILTER over the native scorer must keep exactly the subjects above threshold"
        );
    }

    /// `ORDER BY DESC(<score>(?v))` yields the correct score-descending order and
    /// is reproducible across two runs â the `Stable` native fn is deterministic
    /// under the evaluator's ordering path.
    #[test]
    fn native_score_in_order_by_is_deterministic() {
        const N: usize = 20;
        let mut registry = UserFunctionRegistry::default();
        registry.register_native(
            EX_SCORE,
            Arity::Exact(1),
            Volatility::Stable,
            ratio_score_native_body(N as f64),
        );
        let ds = scored_dataset(N);
        let query =
            format!("SELECT ?s WHERE {{ ?s <{EX_VAL}> ?v }} ORDER BY DESC(<{EX_SCORE}>(?v))");

        let first = run_subject_rows(&ds, &query, &registry);
        // score is strictly increasing in v, so DESC(score) == DESC(v).
        let expected: Vec<String> = (1..=N)
            .rev()
            .map(|i| format!("{EX_SUBJECT_PREFIX}{i}"))
            .collect();
        assert_eq!(
            first, expected,
            "expected score-descending (val-descending) order"
        );

        let second = run_subject_rows(&ds, &query, &registry);
        assert_eq!(
            first, second,
            "ORDER BY over a Stable native fn must be deterministic across runs"
        );
    }

    /// A scorer returning `xsd:double` `NaN` for some rows still yields a
    /// stable *total* order under `ORDER BY`: every input row is present (no row
    /// is dropped for having an incomparable/NaN key) and the row order is
    /// identical across two runs. SPARQL's ORDER BY total order over the
    /// `xsd:double` value space already gives `NaN` a fixed (deterministic,
    /// syntactic-fallback) slot â see `total_order` in `modifier.rs` â so
    /// this test documents that guarantee for a native-fn-derived score rather
    /// than surfacing a latent bug.
    #[test]
    fn native_score_order_by_is_total_over_nan() {
        let mut b = RdfDatasetBuilder::new();
        let val_pred = b.intern_iri(EX_VAL).unwrap();
        let vals: Vec<i64> = (-5..=5).collect();
        for v in &vals {
            let s = b.intern_iri(&format!("{EX_SUBJECT_PREFIX}{v}")).unwrap();
            let lit = b
                .intern_literal(RdfLiteral::typed(v.to_string(), XSD_INTEGER.to_owned()))
                .unwrap();
            b.push_quad(s, val_pred, lit, None).unwrap();
        }
        let ds = b.freeze().expect("freeze");

        let mut registry = UserFunctionRegistry::default();
        registry.register_native(
            EX_SCORE_NAN,
            Arity::Exact(1),
            Volatility::Stable,
            nan_score_native_body(),
        );
        let query =
            format!("SELECT ?s WHERE {{ ?s <{EX_VAL}> ?v }} ORDER BY ASC(<{EX_SCORE_NAN}>(?v))");

        let first = run_subject_rows(&ds, &query, &registry);
        let expected_set: BTreeSet<String> = vals
            .iter()
            .map(|v| format!("{EX_SUBJECT_PREFIX}{v}"))
            .collect();
        assert_eq!(
            first.len(),
            vals.len(),
            "every input row (including NaN-scored ones) must survive ORDER BY"
        );
        assert_eq!(
            first.iter().cloned().collect::<BTreeSet<String>>(),
            expected_set,
            "no row may be dropped or duplicated by a NaN-valued sort key"
        );

        let second = run_subject_rows(&ds, &query, &registry);
        assert_eq!(
            first, second,
            "ORDER BY must be a stable, deterministic total order even with NaN keys present"
        );
    }

    /// FILTER over a `Stable` native scorer, over a dataset large enough to
    /// cross [`crate::parallel::PARALLEL_MIN_ROWS`], returns exactly the
    /// expected rows â proving the native fn is safely usable on the fork-join
    /// parallel path at scale (same answer as the sequential semantics).
    #[test]
    fn native_score_filter_over_parallel_threshold() {
        // Comfortably above PARALLEL_MIN_ROWS (1024) so the FILTER's row count
        // actually crosses the fork-join threshold.
        const N: usize = 1500;
        let mut registry = UserFunctionRegistry::default();
        registry.register_native(
            EX_SCORE,
            Arity::Exact(1),
            Volatility::Stable,
            ratio_score_native_body(N as f64),
        );
        let ds = scored_dataset(N);
        let query =
            format!("SELECT ?s WHERE {{ ?s <{EX_VAL}> ?v . FILTER(<{EX_SCORE}>(?v) > 0.5) }}");

        let first = run_subject_set(&ds, &query, &registry);
        // score(v) = v / 1500 > 0.5  <=>  v > 750.
        let expected: BTreeSet<String> = (751..=N)
            .map(|i| format!("{EX_SUBJECT_PREFIX}{i}"))
            .collect();
        assert_eq!(
            first, expected,
            "parallel-path FILTER over the native scorer must match the sequential answer"
        );

        let second = run_subject_set(&ds, &query, &registry);
        assert_eq!(
            first, second,
            "the parallel-path result must be deterministic across runs"
        );
    }
}

#[cfg(test)]
mod content_fingerprint_tests {
    use std::sync::Arc;

    use purrdf_core::TermValue;

    use super::{
        Arity, BoundFunctionRegistry, ExprFnCall, FnPopulation, NodeKind, TypeConstraint,
        UserFnBody, UserFnParam, UserFunction, UserFunctionRegistry, Volatility,
        content_fingerprint,
    };

    const EX_FN: &str = "http://example.org/ns#fn";
    const EX_OTHER: &str = "http://example.org/ns#other";
    const EX_NATIVE: &str = "http://example.org/ns#native";
    const EX_EXPR: &str = "http://example.org/ns#expr";
    use purrdf_xsd::datatype::XSD_INTEGER;

    /// A fixture body, stored the way a real declaration stores one: as text.
    /// Parsing happens at bind time, against the environment in force — there is
    /// no parse a fixture could do here that would be the right one for every
    /// environment the fixture is later bound against.
    fn body_text(body: &str) -> Arc<str> {
        Arc::from(body)
    }

    /// A SPARQL-bodied function with `required` leading required parameters out of
    /// `params` total, each unconstrained.
    fn sparql_bodied(required: usize, params: usize) -> UserFunction {
        UserFunction {
            params: (0..params)
                .map(|i| UserFnParam {
                    var: format!("p{i}"),
                    constraint: TypeConstraint::default(),
                })
                .collect(),
            required,
            body: body_text("SELECT (1 AS ?result) WHERE {}"),
            kind: UserFnBody::Select,
            return_constraint: TypeConstraint::default(),
        }
    }

    /// A native closure that answers nothing â these fixtures exist to be DECLARED.
    fn null_native() -> super::NativeFnBody {
        Arc::new(|_args: &[&TermValue]| Ok(None))
    }

    /// An expression-bodied closure that answers nothing, standing in for one the
    /// shapes parser would have minted from a `sh:ListParameterExpressionFunction`.
    fn null_expr() -> super::ExprFnBody {
        Arc::new(|_call: &ExprFnCall<'_>| Ok(None))
    }

    /// A registry holding a single SPARQL-bodied function â the declared population.
    fn declared_only() -> UserFunctionRegistry {
        let mut registry = UserFunctionRegistry::default();
        registry.insert(EX_FN, sparql_bodied(1, 1));
        registry
    }

    /// Two independently built registries with equal declarations agree.
    ///
    /// This registry type carries no instance id at all, so there is no
    /// instance-bearing twin to contrast against here â the contrast that proves the
    /// content tier earns its keep lives in `crate::property_fn_plan` and
    /// `crate::agg_fn`, which do have one.
    #[test]
    fn content_fingerprint_is_stable_across_registry_instances() {
        for part in [FnPopulation::Declared, FnPopulation::Injected] {
            assert_eq!(
                content_fingerprint(&declared_only(), part).expect("ok"),
                content_fingerprint(&declared_only(), part).expect("ok"),
            );
        }
    }

    #[test]
    fn content_fingerprint_separates_iri() {
        let mut other = UserFunctionRegistry::default();
        other.insert(EX_OTHER, sparql_bodied(1, 1));
        assert_ne!(
            content_fingerprint(&declared_only(), FnPopulation::Declared).expect("ok"),
            content_fingerprint(&other, FnPopulation::Declared).expect("ok"),
        );
    }

    #[test]
    fn content_fingerprint_separates_arity() {
        let mut two_params = UserFunctionRegistry::default();
        two_params.insert(EX_FN, sparql_bodied(1, 2));
        assert_ne!(
            content_fingerprint(&declared_only(), FnPopulation::Declared).expect("ok"),
            content_fingerprint(&two_params, FnPopulation::Declared).expect("ok"),
            "a second parameter changes the accepted call arity and must reach the digest"
        );

        // The native population's declared `Arity` separates the same way.
        let mut exact = UserFunctionRegistry::default();
        exact.register_native(
            EX_NATIVE,
            Arity::Exact(1),
            Volatility::Stable,
            null_native(),
        );
        let mut at_least = UserFunctionRegistry::default();
        at_least.register_native(
            EX_NATIVE,
            Arity::AtLeast(1),
            Volatility::Stable,
            null_native(),
        );
        assert_ne!(
            content_fingerprint(&exact, FnPopulation::Injected).expect("ok"),
            content_fingerprint(&at_least, FnPopulation::Injected).expect("ok"),
        );
    }

    #[test]
    fn content_fingerprint_separates_volatility() {
        let mut stable = UserFunctionRegistry::default();
        stable.register_native(
            EX_NATIVE,
            Arity::Exact(1),
            Volatility::Stable,
            null_native(),
        );
        let mut volatile = UserFunctionRegistry::default();
        volatile.register_native(
            EX_NATIVE,
            Arity::Exact(1),
            Volatility::Volatile,
            null_native(),
        );
        assert_ne!(
            content_fingerprint(&stable, FnPopulation::Injected).expect("ok"),
            content_fingerprint(&volatile, FnPopulation::Injected).expect("ok"),
            "volatility pins a call to sequential evaluation, so it is a declaration",
        );
    }

    /// A declared parameter's type constraint reaches the digest, and an ABSENT
    /// constraint stays distinguishable from a present one â the presence byte
    /// `append_optional_part` always emits is what guarantees that.
    #[test]
    fn content_fingerprint_separates_parameter_constraints() {
        let mut typed = UserFunctionRegistry::default();
        typed.insert(
            EX_FN,
            UserFunction {
                params: vec![UserFnParam {
                    var: "p0".to_owned(),
                    constraint: TypeConstraint {
                        datatype: Some(XSD_INTEGER.to_owned()),
                        node_kind: None,
                    },
                }],
                ..sparql_bodied(1, 1)
            },
        );
        let mut kinded = UserFunctionRegistry::default();
        kinded.insert(
            EX_FN,
            UserFunction {
                params: vec![UserFnParam {
                    var: "p0".to_owned(),
                    constraint: TypeConstraint {
                        datatype: None,
                        node_kind: Some(NodeKind::Iri),
                    },
                }],
                ..sparql_bodied(1, 1)
            },
        );
        let unconstrained =
            content_fingerprint(&declared_only(), FnPopulation::Declared).expect("ok");
        let typed = content_fingerprint(&typed, FnPopulation::Declared).expect("ok");
        let kinded = content_fingerprint(&kinded, FnPopulation::Declared).expect("ok");
        assert_ne!(unconstrained, typed);
        assert_ne!(unconstrained, kinded);
        assert_ne!(typed, kinded);
    }

    /// The partition, end to end.
    ///
    /// A registry holding BOTH populations must yield two different digests, and â
    /// the half that matters most â the `Declared` digest must be UNCHANGED by adding
    /// an injected native. A consumer rebuilds the declared half by re-parsing the
    /// shapes graph; if a host's own native registrations leaked into that digest, a
    /// perfectly valid restore would be refused for a reason the consumer could never
    /// act on.
    #[test]
    fn content_fingerprint_partitions_declared_from_injected() {
        let mut both = UserFunctionRegistry::default();
        both.insert(EX_FN, sparql_bodied(1, 1));
        both.register_expr(EX_EXPR, Arity::Exact(1), null_expr());

        let declared_before = content_fingerprint(&both, FnPopulation::Declared).expect("ok");
        let injected_before = content_fingerprint(&both, FnPopulation::Injected).expect("ok");
        assert_ne!(
            declared_before, injected_before,
            "the two populations of one registry must never digest alike"
        );

        both.register_native(
            EX_NATIVE,
            Arity::Exact(1),
            Volatility::Stable,
            null_native(),
        );
        assert_eq!(
            content_fingerprint(&both, FnPopulation::Declared).expect("ok"),
            declared_before,
            "adding a host-injected native must NOT move the declared digest"
        );
        assert_ne!(
            content_fingerprint(&both, FnPopulation::Injected).expect("ok"),
            injected_before,
            "...and it must move the injected one, or the requirement it states is empty"
        );
    }

    /// The parser-created `exprs` entries belong to the DECLARED population, not the
    /// injected one, even though their bodies are `Arc<dyn Fn>` closures exactly like
    /// a native's. Registering one must move the declared digest and leave the
    /// injected digest alone â the exact opposite of a native registration.
    #[test]
    fn content_fingerprint_counts_expression_bodied_as_declared() {
        let base = declared_only();
        let declared_before = content_fingerprint(&base, FnPopulation::Declared).expect("ok");
        let injected_before = content_fingerprint(&base, FnPopulation::Injected).expect("ok");

        let mut with_expr = declared_only();
        with_expr.register_expr(EX_EXPR, Arity::Exact(1), null_expr());
        assert_ne!(
            content_fingerprint(&with_expr, FnPopulation::Declared).expect("ok"),
            declared_before,
            "an expression-bodied function is derivable from the shapes graph, so it \
             is part of what a consumer rebuilds and must be bound as declared"
        );
        assert_eq!(
            content_fingerprint(&with_expr, FnPopulation::Injected).expect("ok"),
            injected_before,
            "no host wiring is required to rebuild it, so it states no requirement"
        );
    }

    /// Both populations of an empty registry are pinned â these are the values a
    /// consumer computes for a registry it never received, and they must differ from
    /// each other so an empty declared half is never mistaken for an empty injected
    /// one.
    #[test]
    fn content_fingerprint_empty_registry_is_pinned() {
        let empty_declared =
            content_fingerprint(&UserFunctionRegistry::EMPTY, FnPopulation::Declared).expect("ok");
        let empty_injected =
            content_fingerprint(&UserFunctionRegistry::EMPTY, FnPopulation::Injected).expect("ok");
        assert_eq!(
            content_fingerprint(&UserFunctionRegistry::default(), FnPopulation::Declared)
                .expect("ok"),
            empty_declared
        );
        assert_eq!(
            content_fingerprint(&UserFunctionRegistry::default(), FnPopulation::Injected)
                .expect("ok"),
            empty_injected
        );
        assert_ne!(empty_declared, empty_injected);
        assert_eq!(
            empty_declared.to_hex(),
            "ab87d27763fb403dcd791e76af34dd0852147cf50282a1f1af8ccc87c79cf607",
            "the empty declared-population digest is a persisted constant"
        );
        assert_eq!(
            empty_injected.to_hex(),
            "895304d147d2ab36372ed70cb611cdfa25b621ce374b655bd06b77a708da405b",
            "the empty injected-population digest is a persisted constant"
        );
    }

    /// Two functions that declare identically and compute differently must not
    /// share an identity. While the body was parsed algebra there was no stable
    /// byte form to say so with, so they digested the same and a persisted artifact
    /// bound to one would open against the other.
    #[test]
    fn the_declared_digest_separates_two_identical_declarations_with_different_bodies() {
        let one = {
            let mut registry = UserFunctionRegistry::default();
            registry.insert(EX_FN, sparql_bodied(1, 1));
            registry
        };
        let other = {
            let mut registry = UserFunctionRegistry::default();
            let mut func = sparql_bodied(1, 1);
            func.body = body_text("SELECT (2 AS ?result) WHERE {}");
            registry.insert(EX_FN, func);
            registry
        };
        assert_ne!(
            content_fingerprint(&one, FnPopulation::Declared).expect("ok"),
            content_fingerprint(&other, FnPopulation::Declared).expect("ok"),
            "identical parameters, arity and return type; different body"
        );
    }

    /// The neighbouring valid case, which is the one an over-refusal would break:
    /// the same declaration built twice must still digest identically, or a restore
    /// that should succeed would be refused.
    #[test]
    fn the_declared_digest_is_stable_across_two_identical_builds() {
        let build = || {
            let mut registry = UserFunctionRegistry::default();
            registry.insert(EX_FN, sparql_bodied(1, 1));
            registry
        };
        assert_eq!(
            content_fingerprint(&build(), FnPopulation::Declared).expect("ok"),
            content_fingerprint(&build(), FnPopulation::Declared).expect("ok"),
        );
    }

    /// The `Declared` half must stay rebuildable from the shapes graph alone. It is
    /// a pure function of the declarations, so BINDING a registry — which is where
    /// a host's own relation registry enters the picture — cannot move it. Were the
    /// environment folded in here, a consumer recomputing this digest before wiring
    /// its relations would compute a different value and refuse a valid restore.
    #[test]
    fn binding_does_not_move_the_declared_digest() {
        let mut registry = UserFunctionRegistry::default();
        registry.insert(EX_FN, sparql_bodied(1, 1));
        let before = content_fingerprint(&registry, FnPopulation::Declared).expect("ok");
        let bound = BoundFunctionRegistry::bound_for_test(registry);
        assert_eq!(
            content_fingerprint(bound.declarations(), FnPopulation::Declared).expect("ok"),
            before,
            "a host's wiring is not part of what a shapes graph declares"
        );
    }
}
