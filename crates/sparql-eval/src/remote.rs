// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! SPARQL `SERVICE` federation: the `eval_service` handler and the
//! [`ServiceResolver`] seam.
//!
//! `SERVICE [SILENT] <endpoint> { pattern }` evaluates `pattern` at a remote
//! endpoint and joins the result into the surrounding query. The evaluator stays
//! transport-agnostic: it forwards the inner pattern as a complete standalone
//! `SELECT` query via [`purrdf_sparql_algebra::try_pattern_to_select_query`] to an
//! injected [`ServiceResolver`] and interns the returned bindings into a
//! [`SolutionSeq`]. The carrier projects visible variables while hiding internal
//! witnesses. A body with no visible variables uses a hygienic constant unit
//! column; ingestion removes that transport column and preserves every row in
//! the original zero-column bag. The parser wraps `SERVICE` in
//! `Join(left, Service)`, so `eval_service` returns *only* the remote bag — the
//! existing hash join performs
//! the federation join.
//!
//! # Seam, not a baked client
//!
//! [`ServiceResolver`] is the dependency-inversion seam:
//! [`crate::remote_http::HttpRemoteQuerySource`] builds/decodes SPARQL Protocol
//! requests through a caller-supplied HTTP transport, and
//! [`InProcessServiceResolver`](crate::service::InProcessServiceResolver) dog-foods the
//! local engine in memory. This keeps the core query path wasm-clean and makes `SERVICE`
//! deterministically testable offline.
//!
//! It takes the whole request as one [`ServiceRequest`] value, which is what gives
//! per-service context — headers, credentials, capabilities — somewhere to live other
//! than the service IRI. That context and the policy over it are in [`crate::service`].
//!
//! # Hard-fail vs SILENT
//!
//! SPARQL 1.1 Federated Query §3.2 defines the result of a `SERVICE` clause as the
//! endpoint's answer "in case of a successful service invocation according to the SPARQL
//! protocol, and otherwise Ω0 in case SilentOp is true, and otherwise error". This module
//! reads that literally. Every invocation that does not succeed — a transport error, an
//! undecodable response, a disabled or absent source ([`RemoteError::Unconfigured`], or
//! no source at all), a catalog denial ([`RemoteError::Denied`]), a host denial
//! ([`RemoteError::HostDenied`]), a variable endpoint bound to a term that is not an IRI
//! — is an error without `SILENT` and Ω0, the join identity, with it. Each silenced
//! failure is recorded as a [`SilencedInvocation`](purrdf_core::SilencedInvocation) on
//! the execution's governor evidence, so the answer the specification requires is not
//! also the only trace of the failure.
//!
//! A variable endpoint (`SERVICE ?e`) takes one of two routes, and they issue different
//! numbers of requests. Bound by a pattern earlier in its group, the clause is the right
//! side of a `LATERAL` join and each left solution is substituted into it: one request
//! per left solution, each forwarding that solution's bindings, so two solutions that
//! name the same IRI send it two requests. Bound by the left operand of the group join,
//! `OPTIONAL` or `MINUS` it sits in, or by the other side of a group join, the clause is
//! evaluated apart from those solutions and sends one request to each distinct IRI `?e`
//! takes there (see `service_endpoints`). One that no solution binds names no endpoint
//! and makes no invocation at all, so it is this engine's refusal to evaluate the query
//! as written, an [`EvalError::Unsupported`] with or without `SILENT`.
//!
//! # `SILENT` is about the invocation, never about this engine's budget
//!
//! `SILENT` says "an invocation of a service I name may fail, and I would rather have the
//! rest of my answer than an error". It says nothing about the caller's own governors,
//! so a governor trip reached through a `SERVICE` clause propagates as a truncation
//! whether or not `SILENT` is present (see [`RemoteError::Governed`]), and so does a
//! stack refusal ([`RemoteError::StackExhausted`], [`RemoteError::HostStackExhausted`]):
//! both are this engine running out of what it was given, not the invocation failing.
//! Swallowing a trip to the join identity would leave the surrounding join a no-op and
//! the final result indistinguishable from a complete one — an answer that looks complete
//! and is wrong, which is worse than either an error or an honest partial.
//!
//! # A federated call is governed at both ends
//!
//! The seam takes the execution's [`StopSignal`], and it is polled **before** dispatch, so
//! an expired deadline prevents the request rather than observing it after the network
//! call has already gone out. The signal is also handed to the source itself, so a host
//! transport can consult it while this evaluator is blocked inside the call — the one
//! window in which nothing else can. Both the request and every ingested row are charged,
//! and the response is measured against the intermediate-cell ceiling before a single row
//! of it is interned, so a response arriving from outside the dataset cannot walk past
//! ceilings that bound everything computed inside it.

use purrdf_sparql_algebra::Child;
use std::fmt;
use std::sync::Arc;

use purrdf_core::{DatasetView, RdfDataset, TermValue, TrippedGovernor, ViewTermId};
use purrdf_sparql_algebra::{GraphPattern, GroundTerm, NamedNodePattern, TriplePattern, Variable};

use crate::error::EvalError;
#[cfg(test)]
use crate::eval::materialize_solutions;
use crate::eval::{EvalCtx, EvaluatedOutcome, Outcome};
use crate::governor::lift::{Evaluated, Truncation};
use crate::governor::{GovernorState, QueryGovernors, StopSignal};
use crate::service::ServiceDenial;
use crate::solution::{SolutionSeq, VarSchema};

/// One remote `SELECT` result set, dataset-independent (egress [`TermValue`]
/// space). Dense over `variables`; a `None` cell is an unbound binding.
/// Blank identities are local to this response. Ingestion preserves sharing
/// within it and allocates identities distinct from the caller and other responses.
#[derive(Debug, Clone)]
pub struct ResolvedBindings {
    /// The result variables, in result order.
    pub variables: Vec<Variable>,
    /// One row per solution; `rows[i][j]` is the value of `variables[j]`.
    pub rows: Vec<Vec<Option<TermValue>>>,
    /// Exact cell count of the first response prefix the supplied ceiling refused, when
    /// the source deliberately stopped before materializing it. `rows` is the ordered
    /// prefix that fit.
    pub cell_limit_exceeded_at: Option<u64>,
}

/// A failure while resolving a `SERVICE` step. Whether it aborts the query or is
/// swallowed is decided by `eval_service` from the `SILENT` flag, not here: `SILENT`
/// swallows every variant that is a failure of the invocation, and none of the three
/// that report this engine running out of what it was given ([`Self::Governed`],
/// [`Self::GovernedAfterCompletion`], and the two stack refusals).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum RemoteError {
    /// The endpoint was unreachable / the request failed at the transport layer.
    ///
    /// The text is the host transport's own message: it is data the host supplied,
    /// not a structure this engine can inspect, so it stays text.
    Transport(String),
    /// The endpoint responded, but the body could not be decoded into bindings.
    ///
    /// The text is the host's or the endpoint's own message: data supplied by the
    /// host, kept as text. A failure this engine decoded itself is
    /// [`Self::ResultsDecode`] or [`Self::Forwarded`], which keep their native cause.
    Decode(String),
    /// The endpoint answered with a SPARQL-results JSON document this engine refused
    /// to decode. Keeps the native refusal rather than its rendering.
    ResultsDecode {
        /// The service IRI whose response was refused.
        endpoint: String,
        /// The original grammar, format or language-tag refusal.
        cause: Box<ResultsDecodeCause>,
    },
    /// The in-process evaluation of the forwarded body failed with an error that has no
    /// remote-specific classification. Keeps the original [`EvalError`]; `SILENT`
    /// treats it as an undecodable answer, which is what the outer query observes.
    Forwarded(Box<EvalError>),
    /// Federation is disabled for this source.
    Disabled,
    /// No source is configured that could reach this endpoint: the engine was given
    /// nowhere to send the request — e.g. a host that answers some endpoints in process
    /// and supplied no handler for the rest. Carries the host's explanation.
    ///
    /// Without `SILENT` this is [`EvalError::ServiceUnconfigured`], the same error as
    /// evaluating a `SERVICE` with no source at all.
    ///
    /// The text is the host's own explanation, kept as text.
    Unconfigured(String),
    /// The engine was given no remote query source at all, so there was nowhere to
    /// send the request. Raised by the engine itself, never by a resolver.
    ///
    /// Without `SILENT` this is [`EvalError::ServiceUnconfigured`], the same error as
    /// a source answering [`Self::Unconfigured`].
    NoSource,
    /// A [`ServiceResolver`] refused the service because its per-service policy withheld
    /// a capability — see [`crate::service`].
    ///
    /// Without `SILENT` this surfaces as the structured [`EvalError::ServiceDenied`] —
    /// structured, not a formatted [`EvalError::Remote`], so that a denial raised by a
    /// nested `SERVICE` inside a forwarded body is recognized and re-raised as this
    /// variant, and reported with the same wording at every depth.
    Denied(ServiceDenial),
    /// A [`ServiceResolver`] refused the service by its own policy, with **no catalog
    /// capability** to name as the cause — e.g. a host resolver's own rules (a rate
    /// limit, an allowlist the host keeps outside any installed
    /// [`ServiceCatalog`](crate::service::ServiceCatalog), …)
    /// rather than a withheld [`ServiceCapability`](crate::service::ServiceCapability).
    ///
    /// Its own variant rather than folded into [`Self::Denied`], because [`Self::Denied`]
    /// carries a [`ServiceDenial`] naming a specific withheld capability — that is a fact
    /// about the *catalog's* configuration, and reusing it here would invent a capability
    /// cause the host never stated. Reported instead as "the host denied the request",
    /// which is exactly what is known: a decision, not a reason drawn from policy this
    /// engine can see. Structured for the reason [`Self::Denied`] is.
    HostDenied {
        /// The service IRI that was refused.
        endpoint: String,
        /// The host's own denial message, verbatim.
        message: String,
    },
    /// The host answering the invocation broke the resolver protocol: its handler threw
    /// or rejected, or answered with something that is not an answer — a value the
    /// protocol does not define, a failure kind it does not name. The invocation failed,
    /// so `SILENT` silences it (recorded as [`SilencedKind::Fault`](purrdf_core::SilencedKind::Fault)); without `SILENT` it
    /// is [`EvalError::ServiceHostFault`]. Its own variant rather than
    /// [`Self::Transport`], because the endpoint was never shown to be at fault: the
    /// host's adapter was, and a host reading the evidence is owed that distinction.
    HostFault {
        /// The service IRI whose invocation the host faulted on.
        endpoint: String,
        /// The host's fault, verbatim.
        message: String,
    },
    /// **This engine's own** governor stopped the exchange: the caller's stop signal
    /// fired, or a ceiling was crossed inside the forwarded evaluation.
    ///
    /// Not a failure of the invocation and therefore never silenced — see the module
    /// documentation. A source returns this only for a governor it was handed (the stop
    /// signal threaded into [`ServiceResolver::resolve`]); an endpoint's own overload,
    /// throttling, or timeout is [`Self::Transport`], because that is the caller's
    /// endpoint misbehaving rather than the caller's budget running out.
    Governed(TrippedGovernor),
    /// The host exchange completed after this execution's stop signal fired, so its
    /// response was discarded before decode or ingest.
    ///
    /// This is distinct from [`Self::Governed`] because completing and discarding a
    /// response removes the positional-prefix/resumption claim even though the lower
    /// answer bound remains sound. `SERVICE SILENT` swallows neither variant.
    GovernedAfterCompletion(TrippedGovernor),
    /// An in-process source ran out of stack evaluating the forwarded body: the
    /// [`EvalError::StackExhausted`] of that evaluation, naming the construct.
    ///
    /// Never silenced: the body nests deeper than the stack of the thread evaluating it
    /// can hold, which is a fact about this host rather than about the invocation, and
    /// the same body evaluated locally raises the same typed refusal.
    StackExhausted(&'static str),
    /// An in-process source could not measure its native stack floor.
    /// This execution failure is never swallowed by `SERVICE SILENT`.
    UnknownStackFloor {
        /// The forwarded construct the source could not enter.
        construct: &'static str,
        /// The original stack floor read error.
        cause: purrdf_stack::FloorError,
    },
    /// On `wasm32`, an in-process source's forwarded body nests deeper than the
    /// JavaScript engine's call stack holds: the [`EvalError::HostStackExhausted`] of its
    /// evaluation, naming the construct.
    ///
    /// Never silenced, for the reason [`Self::StackExhausted`] is not.
    HostStackExhausted(&'static str),
    /// An in-process source could not read its admitted dataset snapshot.
    /// This is an execution failure and is never swallowed by `SERVICE SILENT`.
    SourceRead(String),
    /// The shared owned workspace refused growth. The original typed cause
    /// remains at the outer publication boundary; SILENT cannot absorb it.
    WorkspaceStopped,
    /// The asynchronous host cannot allocate another logical exchange identifier.
    /// This execution failure is never swallowed by `SERVICE SILENT`.
    ExchangeIdExhausted,
    /// The endpoint redirected the request and the host could not see the redirect's
    /// status or `Location`: a browser's opaque-redirect response
    /// ([`HttpOutcome::OpaqueRedirect`](crate::remote_http::HttpOutcome::OpaqueRedirect)).
    /// A `SERVICE` never follows a redirect, and this one cannot even be described, so it
    /// is refused. A failure of the invocation: `SERVICE SILENT` absorbs it, recorded as
    /// [`SilencedKind::Transport`](purrdf_core::SilencedKind::Transport).
    OpaqueRedirect {
        /// The service IRI whose request was redirected.
        endpoint: String,
    },
}

/// The native refusal of a SPARQL-results JSON document, as far as the JSON decoder can
/// raise one. Every payload is the decoder's own value, kept so a reader inspects the
/// grammar position, the refused token or the language-tag production directly.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ResultsDecodeCause {
    /// The JSON grammar refused the document at a byte offset.
    Json(purrdf_lex::json::Error),
    /// The document is JSON but violates the results grammar.
    Format(purrdf_sparql_results::ReadRefusal),
    /// A literal carries a language tag the grammar refuses.
    LanguageTag {
        /// The results format being decoded.
        format: &'static str,
        /// The rejected tag, verbatim.
        language: String,
        /// The production that refused it.
        cause: purrdf_iri::langtag::LanguageTagError,
    },
}

impl ResultsDecodeCause {
    /// Move the native refusal out of a decoder error, or give the error back when it
    /// is not one the JSON decoder raises for a malformed document. Decoder-owned text
    /// moves with its original admission and is never copied.
    pub(crate) fn from_error(
        error: purrdf_sparql_results::Error,
    ) -> Result<Self, purrdf_sparql_results::Error> {
        match error {
            purrdf_sparql_results::Error::Json(cause) => Ok(Self::Json(cause)),
            purrdf_sparql_results::Error::Format(cause) => Ok(Self::Format(cause)),
            purrdf_sparql_results::Error::LanguageTag {
                format,
                language,
                cause,
            } => Ok(Self::LanguageTag {
                format,
                language,
                cause,
            }),
            other => Err(other),
        }
    }
}

impl core::fmt::Display for ResultsDecodeCause {
    /// The wording of the decoder error this cause was taken from.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Json(cause) => write!(f, "result format error: SPARQL-JSON: {cause}"),
            Self::Format(cause) => write!(f, "result format error: {cause}"),
            Self::LanguageTag {
                format,
                language,
                cause,
            } => write!(
                f,
                "result format error: {format}: invalid language tag `{language}` ({}: {})",
                cause.diagnostic_code(),
                cause.message()
            ),
        }
    }
}

impl purrdf_hash::error::StructuredError for ResultsDecodeCause {
    purrdf_hash::error_visit! {
        Json(cause) => "service-results-json" { "cause" => Cause(cause) },
        Format(cause) => "service-results-format" { "cause" => Cause(cause) },
        LanguageTag { format, language, cause } => "service-results-language-tag" {
            "format" => Code(format), "language" => Text(language), "cause" => Cause(cause),
        },
    }
}

impl purrdf_hash::error::StructuredError for RemoteError {
    purrdf_hash::error_visit! {
        Transport(message) => "service-transport" { "message" => Message(message) },
        Decode(message) => "service-decode" { "message" => Message(message) },
        ResultsDecode { endpoint, cause } => "service-results-decode" {
            "endpoint" => Iri(endpoint), "cause" => Cause(&**cause),
        },
        Forwarded(error) => "service-forwarded-evaluation" { "cause" => Cause(&**error) },
        Disabled => "service-disabled" {},
        Unconfigured(message) => "service-unconfigured" { "message" => Message(message) },
        NoSource => "service-no-source" {},
        Denied(error) => "service-denied" { "cause" => Cause(error) },
        HostDenied { endpoint, message } => "service-host-denied" {
            "endpoint" => Iri(endpoint), "message" => Message(message),
        },
        HostFault { endpoint, message } => "service-host-fault" {
            "endpoint" => Iri(endpoint), "message" => Message(message),
        },
        Governed(governor) => "service-governed" { "governor" => Record(governor) },
        GovernedAfterCompletion(governor) => "service-governed-after-completion" {
            "governor" => Record(governor),
        },
        StackExhausted(construct) => "service-stack-exhausted" { "construct" => Text(construct) },
        UnknownStackFloor { construct, cause } => "service-stack-floor" { "construct" => Text(construct), "cause" => Cause(cause) },
        HostStackExhausted(construct) => "service-host-stack-exhausted" { "construct" => Text(construct) },
        SourceRead(message) => "service-source-read" { "message" => Text(message) },
        WorkspaceStopped => "service-workspace-stopped" {},
        ExchangeIdExhausted => "service-exchange-id-exhausted" {},
        OpaqueRedirect { endpoint } => "service-opaque-redirect" { "endpoint" => Iri(endpoint) },
    }
}

impl core::fmt::Display for RemoteError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Transport(m) => write!(f, "transport: {m}"),
            Self::Decode(m) => write!(f, "decode: {m}"),
            Self::ResultsDecode { endpoint, cause } => {
                write!(f, "decode: SPARQL-results JSON from <{endpoint}>: {cause}")
            }
            Self::Forwarded(error) => write!(f, "decode: {error}"),
            Self::Disabled => write!(f, "federation disabled"),
            Self::Unconfigured(m) => write!(f, "{m}"),
            Self::NoSource => write!(f, "no remote query source configured"),
            Self::Denied(denial) => write!(f, "denied: {denial}"),
            Self::HostDenied { endpoint, message } => {
                write!(f, "<{endpoint}>: the host denied the request: {message}")
            }
            Self::HostFault { endpoint, message } => {
                write!(
                    f,
                    "<{endpoint}>: the host faulted answering the request: {message}"
                )
            }
            Self::Governed(governor) => write!(f, "governed: {governor}"),
            Self::GovernedAfterCompletion(governor) => {
                write!(f, "governed after completed exchange: {governor}")
            }
            Self::StackExhausted(construct) => {
                write!(f, "{}", EvalError::StackExhausted { construct })
            }
            Self::UnknownStackFloor { construct, cause } => write!(
                f,
                "{}",
                EvalError::UnknownStackFloor {
                    construct,
                    cause: *cause
                }
            ),
            Self::HostStackExhausted(construct) => {
                write!(f, "{}", EvalError::HostStackExhausted { construct })
            }
            Self::SourceRead(message) => write!(f, "dataset read failed: {message}"),
            Self::WorkspaceStopped => EvalError::WorkspaceStopped.fmt(f),
            Self::ExchangeIdExhausted => EvalError::ExchangeIdExhausted.fmt(f),
            Self::OpaqueRedirect { endpoint } => write!(
                f,
                "<{endpoint}>: refused an opaque redirect; the host could not see its status \
                 or Location"
            ),
        }
    }
}

purrdf_hash::error_sources!(RemoteError, patterns Self::UnknownStackFloor { cause, .. } => cause);

/// The one spelling of the message for a `SERVICE` that had no remote query source.
pub(crate) struct NoSourceText<'a>(pub(crate) &'a str);

impl core::fmt::Display for NoSourceText<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "no remote query source configured for SERVICE <{}>",
            self.0
        )
    }
}

purrdf_lex::variant_from!(RemoteError { Denied(ServiceDenial) });

/// The complete `SERVICE` request handed to a [`ServiceResolver`].
///
/// Grouping the request into one value rather than a positional argument list is what
/// gives per-service context a place to live: a resolver keys its
/// [`ServiceProfile`](crate::service::ServiceProfile) off [`Self::endpoint`], and a
/// future field is additive for every implementation instead of a signature break for
/// all of them.
#[derive(Clone, Copy)]
pub struct ServiceRequest<'a> {
    /// The service IRI, exactly as written in the query. A resolver keys its per-service
    /// context off this.
    pub endpoint: &'a str,
    /// The complete standalone SPARQL `SELECT` carrier text. Its projection hides
    /// internal witnesses; a body with no visible variables uses a hygienic unit
    /// transport column that the evaluator removes during ingestion, preserving rows.
    pub query_text: &'a str,
    /// Whether the clause was written `SERVICE SILENT`.
    ///
    /// **Informational, and never a licence to silence anything.** Which failures
    /// `SILENT` swallows is decided by `eval_service` from the error a resolver
    /// returns (see [`crate::service`]'s contract table); a resolver that swallowed its
    /// own failure to an empty result because this flag was set would be reporting an
    /// answer it never established, and the evaluator would have no way to tell.
    ///
    /// It is carried because a *policy* may legitimately depend on it — a host that
    /// declines to spend a credential on a request whose failure the query already
    /// tolerates, for instance — and a resolver cannot state such a rule without seeing
    /// the flag. Whatever the policy answers is classified like any other error.
    pub silent: bool,
    /// The executing query's stop signal, or `None` when the caller set neither a
    /// deadline nor a cancellation. See [`ServiceResolver::resolve`].
    pub stop: Option<&'a Arc<dyn StopSignal>>,
    /// The executing query's inclusive peak intermediate-cell ceiling, when the caller
    /// actually configured one. `None` both when the dimension is unbounded and when it
    /// is engaged only by [`QueryGovernors::METERED`]'s bookkeeping sentinel (an
    /// ungoverned query, or a governed one that set no cell ceiling) — never that
    /// sentinel value itself. See [`ServiceResolver::resolve`].
    pub max_intermediate_cells: Option<u64>,
}

impl fmt::Debug for ServiceRequest<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServiceRequest")
            .field("endpoint", &self.endpoint)
            .field("query_text", &self.query_text)
            .field("silent", &self.silent)
            .field("stop", &self.stop.map(|_| "<signal>"))
            .field("max_intermediate_cells", &self.max_intermediate_cells)
            .finish()
    }
}

impl<'a> ServiceRequest<'a> {
    /// A non-silent, ungoverned request for `query_text` at `endpoint`.
    #[must_use]
    pub const fn new(endpoint: &'a str, query_text: &'a str) -> Self {
        Self {
            endpoint,
            query_text,
            silent: false,
            stop: None,
            max_intermediate_cells: None,
        }
    }

    /// Mark the request as coming from a `SERVICE SILENT` clause.
    #[must_use]
    pub const fn silent(mut self, silent: bool) -> Self {
        self.silent = silent;
        self
    }

    /// Attach the executing query's stop signal.
    #[must_use]
    pub const fn with_stop(mut self, stop: Option<&'a Arc<dyn StopSignal>>) -> Self {
        self.stop = stop;
        self
    }

    /// Attach the executing query's intermediate-cell ceiling.
    #[must_use]
    pub const fn with_max_intermediate_cells(mut self, cells: Option<u64>) -> Self {
        self.max_intermediate_cells = cells;
        self
    }

    /// The stop signal's decision as a [`RemoteError`], if it has already fired.
    ///
    /// Every [`ServiceResolver::resolve`] implementation calls this first: the contract
    /// is that a signal which has already fired **prevents** the exchange rather than
    /// being noticed once it has returned.
    #[must_use]
    pub fn stop_trip(&self) -> Option<RemoteError> {
        self.stop
            .and_then(|signal| signal.poll())
            .map(|cause| RemoteError::Governed(TrippedGovernor::Stopped { cause }))
    }
}

/// The calling execution's query time and a seed derived from its random state, for a
/// resolver that evaluates the forwarded query in process.
///
/// A `SERVICE` clause answered in process is part of the execution that reached it, so
/// its evaluation takes that execution's instant: one request has one `NOW()`. Its
/// random stream starts from a seed derived from the caller's random state and the
/// request, so it differs from the caller's own stream and from another request's, and
/// repeats when the caller's seed does. Neither value is read from the host.
#[derive(Clone, Copy, Debug)]
pub struct ServiceCoordinates<'a> {
    now: &'a purrdf_xsd::temporal::DateTime,
    entropy_seed: u64,
}

impl<'a> ServiceCoordinates<'a> {
    /// Coordinates carrying `now` and `entropy_seed`.
    #[must_use]
    pub const fn new(now: &'a purrdf_xsd::temporal::DateTime, entropy_seed: u64) -> Self {
        Self { now, entropy_seed }
    }

    /// The calling execution's query time.
    #[must_use]
    pub const fn now(&self) -> &'a purrdf_xsd::temporal::DateTime {
        self.now
    }

    /// The seed the forwarded evaluation's random stream starts from.
    #[must_use]
    pub const fn entropy_seed(&self) -> u64 {
        self.entropy_seed
    }

    /// The coordinates `ctx` hands the request for `text` at `endpoint`. The caller's
    /// random state is read, not advanced.
    fn of<D: DatasetView + Sync>(
        ctx: &'a EvalCtx<'_, D>,
        endpoint: &str,
        text: &str,
    ) -> Result<Self, EvalError> {
        let purrdf_xsd::XsdValue::DateTime(now) = &ctx.now else {
            return Err(EvalError::Invariant(
                crate::EvaluatorInvariant::QueryClockNotDateTime,
            ));
        };
        let request = purrdf_hash::fnv::fold(
            purrdf_hash::fnv::fnv1a64(endpoint.as_bytes()),
            text.as_bytes(),
        );
        Ok(Self::new(
            now,
            purrdf_hash::mix::splitmix64_finalize(ctx.rng_state ^ request),
        ))
    }
}

/// A host's certified maximum live bytes during one resolution, including its
/// returned bindings or dynamic error. The grant is acquired before dispatch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServiceWorkspaceCertificate {
    /// Concrete peak requested layouts, including transport and decoded output.
    pub peak_bytes: u64,
}

#[derive(Debug)]
enum ServiceStorage {
    Native(crate::workspace::LexicalFrame),
    Certified(crate::WorkspaceAllocation),
}
impl ServiceStorage {
    fn is_bounded(&self) -> bool {
        match self {
            Self::Native(frame) => frame.workspace().is_bounded(),
            Self::Certified(grant) => grant.is_bounded(),
        }
    }
}

/// Immutable remote bindings retaining their original producer allocation owner.
/// Borrowed payload access permits caller-owned copies; the engine provides no
/// deep Clone or detached bounded extraction.
#[derive(Debug)]
pub struct AdmittedResolvedBindings {
    bindings: ResolvedBindings,
    term_owners: crate::AdmittedVec<crate::WorkspaceAllocation>,
    storage: ServiceStorage,
}
impl AdmittedResolvedBindings {
    /// Borrow columns and rows while their original grant remains live.
    #[must_use]
    pub const fn bindings(&self) -> &ResolvedBindings {
        &self.bindings
    }
    /// Build a response through the original native Memory. Every fresh buffer,
    /// leaf and diagnostic must use this memory or its own admitted owner.
    /// Caller-owned immutable variables may be shallow-cloned.
    /// # Errors
    /// Preserves the first operational refusal or the original invocation error.
    pub fn try_build(
        workspace: &crate::WorkspaceCapability,
        build: impl FnOnce(
            &mut purrdf_lex::allocation::Memory<'_, dyn purrdf_lex::allocation::Admission>,
        ) -> Result<ResolvedBindings, ServiceBuildError>,
    ) -> Result<Self, ServiceResolutionError> {
        let mut frame = crate::workspace::LexicalFrame::new(workspace);
        let result = {
            let admission: &mut dyn purrdf_lex::allocation::Admission = &mut frame;
            build(&mut purrdf_lex::allocation::Memory::new(admission))
        };
        if let Some(error) = frame.take_failure() {
            return Err(ServiceResolutionError::Operational(error));
        }
        match result {
            Ok(bindings) => Ok(Self {
                bindings,
                term_owners: crate::AdmittedVec::new(workspace),
                storage: ServiceStorage::Native(frame),
            }),
            Err(ServiceBuildError::Remote(error)) => Err(ServiceResolutionError::Invocation(
                AdmittedRemoteError::native(error, frame)?,
            )),
            Err(ServiceBuildError::Operational(error)) => {
                Err(ServiceResolutionError::Operational(error))
            }
            Err(ServiceBuildError::Storage(error)) => Err(ServiceResolutionError::Operational(
                frame.storage_error(error, "remote response producer"),
            )),
        }
    }
    pub(crate) fn from_native(
        bindings: ResolvedBindings,
        frame: crate::workspace::LexicalFrame,
        workspace: &crate::WorkspaceCapability,
    ) -> Self {
        Self {
            bindings,
            term_owners: crate::AdmittedVec::new(workspace),
            storage: ServiceStorage::Native(frame),
        }
    }
    /// Only resident producers may move a bare response out of this owner.
    /// # Errors
    /// Returns the intact owner when any original grant is bounded.
    #[expect(
        clippy::result_large_err,
        reason = "refusal returns the intact original bindings and grants without allocating a new error carrier or detaching bounded storage"
    )]
    pub fn try_into_resident(self) -> Result<ResolvedBindings, Self> {
        if self.storage.is_bounded()
            || self
                .term_owners
                .iter()
                .any(crate::WorkspaceAllocation::is_bounded)
        {
            Err(self)
        } else {
            Ok(self.bindings)
        }
    }
}

/// Native producer failures distinguish the language/transport error from
/// operational allocation refusal before immutable error publication.
#[derive(Debug)]
pub enum ServiceBuildError {
    /// Original invocation failure, whose payload was built under Memory.
    Remote(RemoteError),
    /// Already-owned evaluator operational failure.
    Operational(EvalError),
    /// Original native checked-layout, admission or allocator marker.
    Storage(purrdf_lex::allocation::StorageError),
}
purrdf_lex::variant_from!(ServiceBuildError { Storage(purrdf_lex::allocation::StorageError) });
purrdf_lex::variant_from!(ServiceBuildError { Operational(EvalError) });

impl purrdf_hash::error::StructuredError for ServiceBuildError {
    purrdf_hash::error_visit! {
        Remote(error) => "service-build-remote" { "cause" => Cause(error) },
        Operational(error) => "service-build-operational" { "cause" => Cause(error) },
        Storage(error) => "service-build-storage" { "cause" => Cause(error) },
    }
}

#[derive(Debug)]
struct RemoteErrorPayload {
    error: RemoteError,
    storage: ServiceStorage,
    control: crate::WorkspaceAllocation,
}
/// Original invocation failure and its immutable, shallow-cloned physical owner.
#[derive(Clone, Debug)]
pub struct AdmittedRemoteError {
    payload: purrdf_core::small::Shared<RemoteErrorPayload>,
}
impl AdmittedRemoteError {
    fn new(
        error: RemoteError,
        storage: ServiceStorage,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<Self, EvalError> {
        let bytes = purrdf_core::small::Shared::<RemoteErrorPayload>::allocation_layout().size();
        let control = workspace
            .charge(u64::try_from(bytes).map_err(|_| EvalError::WorkspaceBoundOverflow)?)?;
        let payload = purrdf_core::small::Shared::try_new(RemoteErrorPayload {
            error,
            storage,
            control,
        })
        .map_err(|_| EvalError::AllocationFailed {
            construct: "remote error shared control",
        })?;
        Ok(Self { payload })
    }
    pub(crate) fn native(
        error: RemoteError,
        frame: crate::workspace::LexicalFrame,
    ) -> Result<Self, EvalError> {
        let workspace = frame.workspace().clone();
        Self::new(error, ServiceStorage::Native(frame), &workspace)
    }
    pub(crate) fn certified(
        error: RemoteError,
        allocation: crate::WorkspaceAllocation,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<Self, EvalError> {
        Self::new(error, ServiceStorage::Certified(allocation), workspace)
    }
    /// Borrow the original classified error under its original lease.
    #[must_use]
    pub fn error(&self) -> &RemoteError {
        &self.payload.error
    }
    /// A native message factory, with no unpriced formatting fallback.
    /// # Errors
    /// Returns original admission or allocator refusal.
    pub fn message(
        kind: purrdf_core::SilencedKind,
        message: impl fmt::Display,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<Self, EvalError> {
        let mut frame = crate::workspace::LexicalFrame::new(workspace);
        let text = purrdf_lex::allocation::Memory::new(&mut frame)
            .format(&message)
            .map_err(|error| frame.storage_error(error, "remote error text"))?;
        let error = match kind {
            purrdf_core::SilencedKind::Decode => RemoteError::Decode(text),
            purrdf_core::SilencedKind::Unconfigured => RemoteError::Unconfigured(text),
            _ => RemoteError::Transport(text),
        };
        Self::native(error, frame)
    }
    pub(crate) fn into_resident(self) -> Result<RemoteError, Self> {
        if self.payload.storage.is_bounded() || self.payload.control.is_bounded() {
            return Err(self);
        }
        // The resident error is a caller-owned copy; bounded errors cannot enter
        // this compatibility route or lose their original lease.
        Ok(self.error().clone())
    }
}
impl PartialEq for AdmittedRemoteError {
    fn eq(&self, rhs: &Self) -> bool {
        self.error() == rhs.error()
    }
}
impl Eq for AdmittedRemoteError {}
impl fmt::Display for AdmittedRemoteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.error().fmt(f)
    }
}
impl std::error::Error for AdmittedRemoteError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.error())
    }
}

impl purrdf_hash::error::StructuredError for AdmittedRemoteError {
    purrdf_hash::error_visit! {
        @record self { payload } => "service-admitted-error" { "cause" => Cause(self.error()) }
    }
}

/// Physical failures remain a separate, unsilenceable channel.
#[derive(Debug)]
pub enum ServiceResolutionError {
    /// Original native invocation error, retaining its allocation owner.
    Invocation(AdmittedRemoteError),
    /// Typed evaluator failure; operational variants are never silenced.
    Operational(EvalError),
}
purrdf_lex::variant_from!(ServiceResolutionError { Operational(EvalError) });
impl fmt::Display for ServiceResolutionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invocation(error) => error.fmt(f),
            Self::Operational(error) => error.fmt(f),
        }
    }
}
impl std::error::Error for ServiceResolutionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Invocation(error) => Some(error),
            Self::Operational(error) => Some(error),
        }
    }
}

impl purrdf_hash::error::StructuredError for ServiceResolutionError {
    purrdf_hash::error_visit! {
        Invocation(error) => "service-resolution-invocation" { "cause" => Cause(error) },
        Operational(error) => "service-resolution-operational" { "cause" => Cause(error) },
    }
}

/// Retained federation error preserves the original code, denial classification
/// and English presentation across nested in-process resolvers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetainedServiceFailure {
    endpoint: purrdf_lex::allocation::SharedText,
    error: AdmittedRemoteError,
}
impl RetainedServiceFailure {
    pub(crate) fn new(
        endpoint: &str,
        error: AdmittedRemoteError,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<Self, EvalError> {
        Ok(Self {
            endpoint: workspace.authored_text(&endpoint)?,
            error,
        })
    }
    fn into_eval_error(self) -> EvalError {
        if self.error.payload.storage.is_bounded() || self.error.payload.control.is_bounded() {
            return EvalError::RetainedServiceFailure(self);
        }
        EvalError::remote(self.endpoint.as_str(), self.error.error().clone())
    }
    /// Borrow the original invocation error without detaching its owner.
    #[must_use]
    pub const fn remote_error(&self) -> &AdmittedRemoteError {
        &self.error
    }
    /// Stable federation diagnostic classification.
    #[must_use]
    pub fn failure_code(&self) -> crate::protocol::FailureCode {
        crate::protocol::FailureCode::from(self.error.error())
    }
    /// Stable code, including the existing operational source-error identity.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self.error.error() {
            RemoteError::SourceRead(_) | RemoteError::WorkspaceStopped => {
                "native-sparql-source-read"
            }
            _ => self.failure_code().code(),
        }
    }
    fn silenced_kind(&self) -> purrdf_core::SilencedKind {
        match self.error.error() {
            RemoteError::Decode(_)
            | RemoteError::ResultsDecode { .. }
            | RemoteError::Forwarded(_) => purrdf_core::SilencedKind::Decode,
            RemoteError::Disabled => purrdf_core::SilencedKind::Disabled,
            RemoteError::Unconfigured(_) | RemoteError::NoSource => {
                purrdf_core::SilencedKind::Unconfigured
            }
            RemoteError::Denied(_) => purrdf_core::SilencedKind::Denied,
            RemoteError::HostDenied { .. } => purrdf_core::SilencedKind::HostDenied,
            RemoteError::HostFault { .. } => purrdf_core::SilencedKind::Fault,
            _ => purrdf_core::SilencedKind::Transport,
        }
    }
}
impl fmt::Display for RetainedServiceFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.error.error() {
            RemoteError::Denied(denial) => write!(f, "SERVICE federation denied: {denial}"),
            RemoteError::HostDenied { endpoint, message } => write!(
                f,
                "SERVICE <{endpoint}>: the host denied the request: {message}"
            ),
            RemoteError::HostFault { endpoint, message } => write!(
                f,
                "SERVICE <{endpoint}>: the host faulted answering the request: {message}"
            ),
            RemoteError::Unconfigured(message) => write!(
                f,
                "SERVICE federation error: SERVICE <{}>: {message}",
                self.endpoint.as_str()
            ),
            RemoteError::NoSource => write!(
                f,
                "SERVICE federation error: {}",
                NoSourceText(self.endpoint.as_str())
            ),
            RemoteError::SourceRead(message) => write!(f, "dataset read failed: {message}"),
            other => write!(
                f,
                "SERVICE federation error: SERVICE <{}>: {other}",
                self.endpoint.as_str()
            ),
        }
    }
}
impl std::error::Error for RetainedServiceFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

impl purrdf_hash::error::StructuredError for RetainedServiceFailure {
    purrdf_hash::error_visit! {
        @record self { endpoint, error } => "service-retained-failure" {
            "endpoint" => Iri(self.endpoint.as_str()), "cause" => Cause(&self.error),
        }
    }
}

/// A source that resolves a forwarded SPARQL `SELECT` query at a `SERVICE`
/// endpoint. Object-safe so [`EvalCtx`] can hold a `&dyn ServiceResolver`.
pub trait ServiceResolver {
    /// Forward [`ServiceRequest::query_text`] (a complete standalone `SELECT`
    /// carrier) to [`ServiceRequest::endpoint`] and return its result columns and
    /// rows. For a body with no visible variables, the evaluator removes the
    /// carrier's hygienic unit transport column while preserving every row.
    ///
    /// [`ServiceRequest::stop`] is the executing query's [`StopSignal`], or `None` when
    /// the caller set no
    /// deadline and no cancellation. An implementation **must** poll it before it starts
    /// the exchange, and should poll it again anywhere it would otherwise wait: this is
    /// the only governor that can act while the evaluator is blocked inside this call, and
    /// a federated call is where an unbounded wait is most likely. Report a fired signal as
    /// [`RemoteError::Governed`] — never as [`RemoteError::Transport`], which `SILENT` is
    /// entitled to swallow.
    ///
    /// # What a transport that cannot abandon an exchange still gets, and what it loses
    ///
    /// Polling mid-exchange is a capability, not an obligation: plenty of HTTP clients
    /// cannot cancel a request they are already inside, and nothing here forces a host to
    /// write one that can. So the contract is stated for both cases, and the difference
    /// between them is pinned by the frozen governor corpus
    /// (`vectors/sparql-governors/`, the `service-*-transport-*` cases) rather than left
    /// to a reader's judgement.
    ///
    /// A transport that **ignores** `stop` still degrades only to **per-request
    /// granularity**, never to unboundedness. The signal is polled by the evaluator
    /// immediately before dispatch and the request is charged before it is issued, so a
    /// signal that was already firing prevents the call, and one that fires during the
    /// call is observed the moment control returns. The corpus pins that a cancellation
    /// raised while a deaf transport is mid-exchange reaches the same outcome
    /// (`stopped cancelled`) and the same exchange count (one) as it does through an
    /// honouring transport.
    ///
    /// What the deaf transport loses is the **positional-prefix claim** on the
    /// certificate. The distinction is not about how much was computed — both cases carry
    /// the same rows — but about what a caller may do next. An honouring transport
    /// *abandons* the exchange, so the answer that would have followed was never
    /// established and the rows in hand are still the true output's first rows, in order:
    /// [`PartialSparqlResult::is_positional_prefix`](crate::PartialSparqlResult::is_positional_prefix)
    /// stays `true`, preserving the relation needed to resume under a deterministic
    /// ceiling. A deaf transport *completes* the exchange and the evaluator then discards its response,
    /// so rows that would have been established are absent from the middle of the answer
    /// rather than from its end; the positional claim is withdrawn (`false`) and with it
    /// the resumption licence. The multiset bound is unaffected — the certificate is
    /// [`PartialAnswers::Certain`](crate::PartialAnswers::Certain) either way — because
    /// every row handed back was genuinely established.
    ///
    /// Both halves are worth stating plainly: honouring `stop` is not required for
    /// soundness, and it does buy the caller something concrete.
    ///
    /// [`ServiceRequest::max_intermediate_cells`] is the executing query's inclusive
    /// peak-cell ceiling. A
    /// source that decodes or evaluates bindings itself must stop before materializing a
    /// response prefix wider than that bound and report the exact first refused size in
    /// [`ResolvedBindings::cell_limit_exceeded_at`]. The evaluator repeats the check during
    /// ingest, so a source that cannot implement bounded decode remains sound, but it gives
    /// up the allocation protection at its own side of the seam.
    ///
    /// # Errors
    ///
    /// Returns [`RemoteError`] on transport or decode failure, when a per-service
    /// capability was withheld ([`RemoteError::Denied`]), or when the host refused
    /// ([`RemoteError::HostDenied`]) — each of which `eval_service` swallows under
    /// `SILENT` — or [`RemoteError::Governed`], which it never swallows. See
    /// [`crate::service`]'s `SILENT` contract table.
    fn resolve(&self, request: ServiceRequest<'_>) -> Result<ResolvedBindings, RemoteError>;

    /// A concrete upper bound for all fresh live producer allocations, including
    /// returned bindings and dynamic errors, before opaque host dispatch. Native
    /// implementations override `resolve_admitted` and need no certificate.
    fn workspace_certificate(
        &self,
        _request: ServiceRequest<'_>,
    ) -> Option<ServiceWorkspaceCertificate> {
        None
    }

    /// Resolve through an original native owner or an honest full peak grant.
    /// A missing opaque certificate fails BEFORE host dispatch in bounded mode.
    /// # Errors
    /// Preserves typed physical refusal and retained invocation failure.
    fn resolve_admitted(
        &self,
        request: ServiceRequest<'_>,
        workspace: crate::WorkspaceCapability,
    ) -> Result<AdmittedResolvedBindings, ServiceResolutionError> {
        if let Some(trip) = request.stop_trip() {
            return Err(invocation_error(trip, &workspace)?);
        }
        if !workspace.is_bounded() {
            let result = self.resolve(request);
            return match result {
                Ok(bindings) => Ok(AdmittedResolvedBindings::from_native(
                    bindings,
                    crate::workspace::LexicalFrame::new(&workspace),
                    &workspace,
                )),
                Err(error) => Err(invocation_error(error, &workspace)?),
            };
        }
        let certificate = self
            .workspace_certificate(request)
            .ok_or(EvalError::WorkspaceUnpriced("opaque SERVICE resolver"))?;
        let allocation = workspace.charge(certificate.peak_bytes)?;
        match self.resolve(request) {
            Ok(bindings) => Ok(AdmittedResolvedBindings {
                bindings,
                term_owners: crate::AdmittedVec::new(&workspace),
                storage: ServiceStorage::Certified(allocation),
            }),
            Err(error) => Err(ServiceResolutionError::Invocation(
                AdmittedRemoteError::certified(error, allocation, &workspace)?,
            )),
        }
    }

    /// [`Self::resolve_admitted`], with the calling execution's coordinates. The
    /// evaluator dispatches every `SERVICE` request through this method.
    ///
    /// A resolver that answers by exchange with an endpoint has no use for them, and
    /// the default forwards to [`Self::resolve_admitted`]. A resolver that evaluates
    /// the forwarded query in process overrides this and evaluates under them, so the
    /// forwarded evaluation reads no host clock or entropy. A resolver that dispatches
    /// to other resolvers overrides it to pass them on.
    ///
    /// # Errors
    /// Those of [`Self::resolve_admitted`].
    fn resolve_coordinated(
        &self,
        request: ServiceRequest<'_>,
        workspace: crate::WorkspaceCapability,
        coordinates: ServiceCoordinates<'_>,
    ) -> Result<AdmittedResolvedBindings, ServiceResolutionError> {
        let _ = coordinates;
        self.resolve_admitted(request, workspace)
    }
}

/// Strip every blank-node-carrying `VALUES` pushdown restriction from `pattern` before it
/// is serialized for a `SERVICE` request — the forwarding path's ONE consumer
/// ([`eval_service`], immediately before `pattern_to_select_query`). Never called from
/// local evaluation, which walks the unsanitized `pattern` returned by
/// [`crate::expr::substitute_pattern`] directly.
///
/// # What is being stripped, and why it is safe to drop rather than forward or refuse
///
/// [`crate::expr::substitute_pattern`]'s Values-Insertion rewrite (`join_leaf_with_values`,
/// `wrap_with_expr_term_only_values`) wraps a correlated `LATERAL`'s substituted leaves in
/// `Join(leaf, Values { v → outer_term })`: a SEMI-JOIN PUSHDOWN that restricts the
/// evaluation to the outer row's bindings. It is an OPTIMIZATION, not the sole source of
/// that restriction — [`crate::binop::begin_lateral`]'s own compatibility merge, joining
/// every row this node returns against the outer row μ on their shared variables, filters
/// to the identical rows regardless of whether the remote endpoint was ever told about the
/// restriction.
///
/// Blank-node scope is dataset-local (RDF 1.1 §3.4 / RDF 1.2 §3.5): the outer row's blank
/// node is a value THIS engine minted over THIS dataset, so no solution a remote endpoint
/// returns can ever bind the shared variable to that same node — the compatibility merge
/// above reduces every such row to incompatible, hence dropped, regardless of what the
/// remote sent back. Dropping the restriction from the FORWARDED TEXT therefore changes
/// nothing about the FINAL answer: the remote instead answers unrestricted for that
/// variable (a superset the local merge narrows back down to the same rows a satisfiable
/// restriction would have produced), while a request that included the restriction could
/// only ever have been satisfied by an endpoint that happens to share the exact same blank
/// node under the exact same scope — which, by construction, no other engine's dataset
/// does. Either way, the merge — not the pushdown — is what makes the joined result
/// correct; the pushdown is disposable.
///
/// The two alternatives are worse. Serializing the cell as `_:label` produces syntax the
/// `VALUES`/`DataBlock` grammar does not admit — it permits IRIs, literals, `UNDEF`, and,
/// in SPARQL 1.2, ground triple terms, but never a blank node — so a conforming endpoint
/// syntax-errors the request; under `SERVICE SILENT` that rejection becomes the join
/// identity for a request that had a perfectly well-defined answer, and a non-silent
/// `SERVICE` would instead surface a confusing remote syntax error for it. Refusing to forward
/// at all would deliver a real answer by refusal. Stripping is the only one of the three
/// that is both legal SPARQL and loses no information the local merge does not already
/// supply.
///
/// # Every stripped column is injection-produced, never user-written
///
/// The SPARQL `DataBlockValue` grammar admits no blank-node spelling, so
/// [`purrdf_sparql_algebra::parser`] never produces a `VALUES`/`BIND` block whose cell is
/// [`GroundTerm::BlankNode`] — see that variant's own doc ("injection-only"). The only
/// producer is the Values-Insertion rewrite named above, so a column this function strips
/// was never something the query author wrote; it is always bookkeeping this evaluator
/// itself added a moment earlier, for its own optimization purposes, and safe to remove
/// again for the same reason it was safe to add.
///
/// # The walk
///
/// Exhaustive over [`GraphPattern`], so an injected `Values` node is found no differently
/// wherever Values-Insertion placed it — wrapped around a leaf at any depth, inside a
/// `Filter`/`Extend`/`OrderBy`/`Group`'s term-only wrapper, nested inside another `SERVICE`
/// or `LATERAL`, and so on. [`GroundTerm::Triple`] nests, so a cell is inspected
/// transitively: a ground quoted triple containing a blank node ANYWHERE in its
/// subject/object tree is stripped exactly like a bare blank-node cell.
///
/// The copy is built over an explicit stack of frames, one per node whose sanitized
/// children are still being collected, so a body nested to any depth is rebuilt on
/// constant machine stack: a node is entered before its children, its children are
/// entered left to right, and the node is rebuilt from their sanitized copies once the
/// last of them is done.
#[cfg(test)]
fn sanitize_forwarded_body(pattern: &GraphPattern) -> GraphPattern {
    let mut frame = crate::workspace::LexicalFrame::new(&crate::WorkspaceCapability::resident());
    sanitize_forwarded_body_with_memory(
        pattern,
        &mut purrdf_lex::allocation::Memory::new(&mut frame),
    )
    .expect("resident SERVICE sanitization allocation failed")
}

fn service_storage(
    error: purrdf_lex::allocation::StorageError,
    memory: &mut crate::expr::CorrelatedMemory<'_>,
) -> EvalError {
    memory
        .admission_mut()
        .storage_error(error, "SERVICE forwarded body")
}

fn service_child<T: purrdf_sparql_algebra::Subtree + purrdf_lex::walk::Dismantle>(
    value: T,
    memory: &mut crate::expr::CorrelatedMemory<'_>,
) -> Result<Child<T>, EvalError> {
    let layout = core::alloc::Layout::new::<T>();
    memory
        .add_bytes(layout.size())
        .map_err(|e| service_storage(e, memory))?;
    purrdf_core::small::try_boxed(value)
        .map(Child::from)
        .map_err(|_| EvalError::AllocationFailed {
            construct: "SERVICE child",
        })
}

fn clone_service_slice<T, U>(
    values: &[T],
    memory: &mut crate::expr::CorrelatedMemory<'_>,
    mut clone: impl FnMut(
        &T,
        &mut crate::expr::CorrelatedMemory<'_>,
    ) -> Result<U, purrdf_lex::allocation::StorageError>,
) -> Result<Vec<U>, EvalError> {
    let mut result = Vec::new();
    memory
        .reserve(&mut result, values.len())
        .map_err(|e| service_storage(e, memory))?;
    for value in values {
        result.push(clone(value, memory).map_err(|e| service_storage(e, memory))?);
    }
    Ok(result)
}

fn sanitize_forwarded_body_with_memory(
    pattern: &GraphPattern,
    memory: &mut crate::expr::CorrelatedMemory<'_>,
) -> Result<GraphPattern, EvalError> {
    struct Frame<'a> {
        node: &'a GraphPattern,
        children: Vec<GraphPattern>,
    }
    let mut frames: Vec<Frame<'_>> = Vec::new();
    let mut entering = Some(pattern);
    loop {
        if let Some(node) = entering.take() {
            #[cfg(test)]
            purrdf_sparql_algebra::NodeRef::Pattern(node).for_each_child(|child| {
                if !matches!(child, purrdf_sparql_algebra::NodeRef::Pattern(_)) {
                    crate::op_count::count_copied(child);
                }
            });
            memory
                .push(
                    &mut frames,
                    Frame {
                        node,
                        children: Vec::new(),
                    },
                )
                .map_err(|e| service_storage(e, memory))?;
        }
        let frame = frames
            .last_mut()
            .expect("a frame is open until the root is rebuilt");
        if let Some(child) = nth_child_pattern(frame.node, frame.children.len()) {
            entering = Some(child);
            continue;
        }
        let Frame { node, children } = frames.pop().expect("the frame is open");
        let rebuilt = rebuild_sanitized_with_memory(node, children, memory)?;
        match frames.last_mut() {
            None => {
                memory
                    .release_vec(frames)
                    .map_err(|e| service_storage(e, memory))?;
                return Ok(rebuilt);
            }
            Some(parent) => memory
                .push(&mut parent.children, rebuilt)
                .map_err(|e| service_storage(e, memory))?,
        }
    }
}

/// The `index`th child pattern of `node`, in the order [`sanitize_forwarded_body_with_memory`]
/// rebuilds them: left before right, a union's arms in order.
fn nth_child_pattern(node: &GraphPattern, index: usize) -> Option<&GraphPattern> {
    match node {
        GraphPattern::Bgp { .. }
        | GraphPattern::Path { .. }
        | GraphPattern::PropertyFunction(_)
        | GraphPattern::Values { .. } => None,
        GraphPattern::Join { left, right }
        | GraphPattern::LeftJoin { left, right, .. }
        | GraphPattern::Lateral { left, right }
        | GraphPattern::Apply { left, right, .. }
        | GraphPattern::Minus { left, right } => match index {
            0 => Some(left),
            1 => Some(right),
            _ => None,
        },
        GraphPattern::Union { arms } => arms.get(index),
        GraphPattern::Filter { inner, .. }
        | GraphPattern::Graph { inner, .. }
        | GraphPattern::Extend { inner, .. }
        | GraphPattern::Unfold { inner, .. }
        | GraphPattern::Service { inner, .. }
        | GraphPattern::OrderBy { inner, .. }
        | GraphPattern::Project { inner, .. }
        | GraphPattern::ProjectStar { inner, .. }
        | GraphPattern::Distinct { inner }
        | GraphPattern::Reduced { inner }
        | GraphPattern::Slice { inner, .. }
        | GraphPattern::Group { inner, .. } => (index == 0).then_some(inner),
    }
}

/// `node`, rebuilt from `children` — the sanitized copies of its child patterns, in
/// [`nth_child_pattern`]'s order — for [`sanitize_forwarded_body_with_memory`].
fn rebuild_sanitized_with_memory(
    node: &GraphPattern,
    children: Vec<GraphPattern>,
    memory: &mut crate::expr::CorrelatedMemory<'_>,
) -> Result<GraphPattern, EvalError> {
    let child_bytes = core::alloc::Layout::array::<GraphPattern>(children.capacity())
        .map_err(|_| EvalError::WorkspaceBoundOverflow)?
        .size();
    if matches!(node, GraphPattern::Union { .. }) {
        return Ok(GraphPattern::Union {
            arms: purrdf_sparql_algebra::Chain::try_from(children)
                .expect("a UNION retains at least two arms"),
        });
    }
    let mut children = children.into_iter();
    let mut next = || {
        children
            .next()
            .expect("every child pattern is sanitized before its parent is rebuilt")
    };
    let rebuilt = match node {
        // Leaves with no child pattern and no `Values` cells to inspect.
        GraphPattern::Bgp { patterns } => GraphPattern::Bgp {
            patterns: clone_service_slice(patterns, memory, TriplePattern::clone_with_memory)?,
        },
        GraphPattern::Path {
            subject,
            path,
            object,
        } => GraphPattern::Path {
            subject: subject
                .clone_with_memory(memory)
                .map_err(|e| service_storage(e, memory))?,
            path: path
                .clone_with_memory(memory)
                .map_err(|e| service_storage(e, memory))?,
            object: object
                .clone_with_memory(memory)
                .map_err(|e| service_storage(e, memory))?,
        },
        GraphPattern::PropertyFunction(call) => GraphPattern::PropertyFunction(
            call.clone_with_memory(memory)
                .map_err(|e| service_storage(e, memory))?,
        ),
        // The one node kind that can carry the hazard directly.
        GraphPattern::Values {
            variables,
            bindings,
        } => {
            let (variables, bindings) =
                strip_blank_columns_with_memory(variables, bindings, memory)?;
            GraphPattern::Values {
                variables,
                bindings,
            }
        }
        // The one node kind whose child, once sanitized, may need collapsing out of the
        // tree — see `join_dropping_empty_values`.
        GraphPattern::Join { .. } => {
            let left = next();
            let right = next();
            join_dropping_empty_values_with_memory(left, right, memory)?
        }
        // Every other node kind is rebuilt around its sanitized children as written: it
        // carries no `Values` cells of its own, and the wrapper Values-Insertion may
        // have added around it sits as one of ITS children, reached through the `Join`
        // arm above.
        GraphPattern::LeftJoin { expression, .. } => GraphPattern::LeftJoin {
            left: service_child(next(), memory)?,
            right: service_child(next(), memory)?,
            expression: expression
                .as_ref()
                .map(|e| e.clone_with_memory(memory))
                .transpose()
                .map_err(|e| service_storage(e, memory))?,
        },
        GraphPattern::Lateral { .. } => GraphPattern::Lateral {
            left: service_child(next(), memory)?,
            right: service_child(next(), memory)?,
        },
        GraphPattern::Apply { policy, .. } => GraphPattern::Apply {
            left: service_child(next(), memory)?,
            right: service_child(next(), memory)?,
            policy: policy
                .clone_box_with_memory(memory)
                .map_err(|e| service_storage(e, memory))?,
        },
        GraphPattern::Filter { expr, .. } => GraphPattern::Filter {
            expr: expr
                .clone_with_memory(memory)
                .map_err(|e| service_storage(e, memory))?,
            inner: service_child(next(), memory)?,
        },
        GraphPattern::Union { .. } => {
            unreachable!("union moves its admitted arms before child iteration")
        }
        GraphPattern::Graph { name, .. } => GraphPattern::Graph {
            name: name.clone(),
            inner: service_child(next(), memory)?,
        },
        GraphPattern::Extend {
            variable,
            expression,
            ..
        } => GraphPattern::Extend {
            inner: service_child(next(), memory)?,
            variable: variable.clone(),
            expression: expression
                .clone_with_memory(memory)
                .map_err(|e| service_storage(e, memory))?,
        },
        GraphPattern::Unfold {
            expression,
            element,
            companion,
            ..
        } => GraphPattern::Unfold {
            inner: service_child(next(), memory)?,
            expression: expression
                .clone_with_memory(memory)
                .map_err(|e| service_storage(e, memory))?,
            element: element.clone(),
            companion: companion.clone(),
        },
        GraphPattern::Minus { .. } => GraphPattern::Minus {
            left: service_child(next(), memory)?,
            right: service_child(next(), memory)?,
        },
        GraphPattern::Service { name, silent, .. } => GraphPattern::Service {
            name: name.clone(),
            inner: service_child(next(), memory)?,
            silent: *silent,
        },
        GraphPattern::OrderBy { expression, .. } => GraphPattern::OrderBy {
            inner: service_child(next(), memory)?,
            expression: clone_service_slice(
                expression,
                memory,
                purrdf_sparql_algebra::OrderExpression::clone_with_memory,
            )?,
        },
        GraphPattern::Project { variables, .. } => GraphPattern::Project {
            inner: service_child(next(), memory)?,
            variables: clone_service_slice(variables, memory, |v, _| Ok(v.clone()))?,
        },
        GraphPattern::ProjectStar { variables, .. } => GraphPattern::ProjectStar {
            inner: service_child(next(), memory)?,
            variables: variables.clone(),
        },
        GraphPattern::Distinct { .. } => GraphPattern::Distinct {
            inner: service_child(next(), memory)?,
        },
        GraphPattern::Reduced { .. } => GraphPattern::Reduced {
            inner: service_child(next(), memory)?,
        },
        GraphPattern::Slice { start, length, .. } => GraphPattern::Slice {
            inner: service_child(next(), memory)?,
            start: *start,
            length: *length,
        },
        GraphPattern::Group {
            variables,
            aggregates,
            ..
        } => GraphPattern::Group {
            inner: service_child(next(), memory)?,
            variables: clone_service_slice(variables, memory, |v, _| Ok(v.clone()))?,
            aggregates: clone_service_slice(aggregates, memory, |(v, a), m| {
                Ok((v.clone(), a.clone_with_memory(m)?))
            })?,
        },
    };
    drop(children);
    memory
        .release_bytes(child_bytes)
        .map_err(|e| service_storage(e, memory))?;
    Ok(rebuilt)
}

/// Whether `term` is a blank node, or a ground RDF 1.2 quoted triple that transitively
/// contains one anywhere in its subject/object tree — [`GroundTriple::predicate`] is
/// always an IRI, so only the two nested positions are inspected, subject before
/// object, over a work list that ends at the first blank node found.
fn ground_term_has_blank_node_with_memory(
    term: &GroundTerm,
    memory: &mut crate::expr::CorrelatedMemory<'_>,
) -> Result<bool, EvalError> {
    let mut pending = purrdf_lex::walk::WorkList::<_, 8>::with(term);
    let mut found = false;
    while let Some(term) = pending.pop() {
        match term {
            GroundTerm::NamedNode(_) | GroundTerm::Literal(_) => {}
            GroundTerm::BlankNode(_) => {
                found = true;
                break;
            }
            GroundTerm::Triple(t) => {
                for child in [&t.object, &t.subject] {
                    pending
                        .try_push_admitted(child, memory)
                        .map_err(|e| service_storage(e, memory))?;
                }
            }
        }
    }
    pending
        .release_admitted(memory)
        .map_err(|e| service_storage(e, memory))?;
    Ok(found)
}

/// The original ordered column and row buffers of a forwarded VALUES block.
type ForwardedValues = (Vec<Variable>, Vec<Vec<Option<GroundTerm>>>);

/// Remove every column of a `Values` block whose cell, in ANY row, is a blank node or a
/// ground triple transitively containing one — [`sanitize_forwarded_body_with_memory`]'s core rewrite.
/// Preserves the order of the surviving columns and the row count exactly (an `UNDEF`
/// cell, `None`, never carries a blank node, so it never causes a column to be dropped).
///
/// A `Values` block with no blank-carrying column (the overwhelmingly common case: every
/// user-written block, and every injected IRI/literal/ground-triple-without-a-blank
/// pushdown) is returned with its `Vec`s cloned but otherwise byte-for-byte unchanged —
/// there is no column to remove, so `keep` is all-`true` and the filter below is a no-op
/// pass.
fn strip_blank_columns_with_memory(
    variables: &[Variable],
    bindings: &[Vec<Option<GroundTerm>>],
    memory: &mut crate::expr::CorrelatedMemory<'_>,
) -> Result<ForwardedValues, EvalError> {
    let mut keep = Vec::new();
    for column in 0..variables.len() {
        let mut keep_column = true;
        for row in bindings {
            if let Some(Some(term)) = row.get(column)
                && ground_term_has_blank_node_with_memory(term, memory)?
            {
                keep_column = false;
                break;
            }
        }
        memory
            .push(&mut keep, keep_column)
            .map_err(|e| service_storage(e, memory))?;
    }
    let mut new_variables = Vec::new();
    for (v, k) in variables.iter().zip(&keep) {
        if *k {
            memory
                .push(&mut new_variables, v.clone())
                .map_err(|e| service_storage(e, memory))?;
        }
    }
    let mut new_bindings = Vec::new();
    for row in bindings {
        let mut cells = Vec::new();
        for (cell, k) in row.iter().zip(&keep) {
            if *k {
                let value = cell
                    .as_ref()
                    .map(|v| v.clone_with_memory(memory))
                    .transpose()
                    .map_err(|e| service_storage(e, memory))?;
                memory
                    .push(&mut cells, value)
                    .map_err(|e| service_storage(e, memory))?;
            }
        }
        memory
            .push(&mut new_bindings, cells)
            .map_err(|e| service_storage(e, memory))?;
    }
    memory
        .release_vec(keep)
        .map_err(|e| service_storage(e, memory))?;
    Ok((new_variables, new_bindings))
}

/// `Join(x, Values { variables: [], bindings: [[]] })` — a `Values` block
/// [`strip_blank_columns_with_memory`] emptied of every column — is exactly the join identity
/// (`identity_seq`: one row, zero bindings), so `Join(x, that)` and `Join(that, x)` both
/// collapse to `x` rather than being serialized as a `VALUES { }` block, which the SPARQL
/// grammar does not admit as a standalone group graph pattern element. The row-count
/// guard (not merely `variables.is_empty()`) is deliberate: [`strip_blank_columns_with_memory`]
/// preserves row count exactly, so an all-columns-stripped block still carries its
/// original row count, and an emptied block is the join identity only when that count is
/// the single row Values-Insertion always injects — a hypothetical zero-row all-columns
/// block (the empty relation, `FALSE`) is NOT the identity and must not be collapsed away.
///
/// A block joined beside a filtered pattern is moved beneath its filters where that
/// changes no answer — see [`sink_values_under_filters_with_memory`].
fn join_dropping_empty_values_with_memory(
    left: GraphPattern,
    right: GraphPattern,
    memory: &mut crate::expr::CorrelatedMemory<'_>,
) -> Result<GraphPattern, EvalError> {
    Ok(if is_join_identity_values(&right) {
        left
    } else if is_join_identity_values(&left) {
        right
    } else if matches!(left, GraphPattern::Filter { .. })
        && matches!(right, GraphPattern::Values { .. })
    {
        sink_values_under_filters_with_memory(left, right, memory)?
    } else {
        GraphPattern::Join {
            left: service_child(left, memory)?,
            right: service_child(right, memory)?,
        }
    })
}

/// `Join(Filter(…Filter(x, e1)…, eN), values)` — the shape Values Insertion builds when it
/// joins a one-row `VALUES` block beside a filtered pattern — rewritten so the block sits
/// beneath the filters: `Filter(…Filter(Join(x, values), e1)…, eN)`.
///
/// # Why
///
/// The forwarded text. A `FILTER` constrains its whole group, so the first shape can only
/// be written with the filtered pattern braced as a group of its own — one nesting level
/// per wrapper, each a level of the parser's recursion — and a body the parser admitted
/// could be forwarded as text needing twice its stack. The second is written flat, as the
/// source was.
///
/// # Why the answer does not change
///
/// The block moves beneath a filter only when the filter mentions none of its variables
/// (counting every variable of an `EXISTS` pattern inside it): such a filter reads nothing
/// the join adds, so joining before or after it keeps the same rows. The first filter that
/// does mention one stops the descent. Below it, the block is dropped rather than joined
/// again when the pattern there already joins the identical one-row, fully bound block at
/// the root of its own filter chain — the shape Values Insertion builds for a filter that
/// reads the variable itself: every row there already binds each of the block's
/// variables to the block's own value, so joining the block again is the identity.
fn sink_values_under_filters_with_memory(
    filtered: GraphPattern,
    values: GraphPattern,
    memory: &mut crate::expr::CorrelatedMemory<'_>,
) -> Result<GraphPattern, EvalError> {
    let GraphPattern::Values {
        variables: block_vars,
        ..
    } = &values
    else {
        return Ok(GraphPattern::Join {
            left: service_child(filtered, memory)?,
            right: service_child(values, memory)?,
        });
    };
    let mut conditions = Vec::new();
    let mut rest = filtered;
    loop {
        match rest {
            GraphPattern::Filter { expr, inner }
                if !mentions_any_admitted(&expr, block_vars, memory)? =>
            {
                memory
                    .push(&mut conditions, expr)
                    .map_err(|e| service_storage(e, memory))?;
                rest = inner.into_inner();
            }
            other => {
                rest = other;
                break;
            }
        }
    }
    let mut pattern = if joins_identical_block_with_memory(&rest, &values, memory)? {
        rest
    } else {
        GraphPattern::Join {
            left: service_child(rest, memory)?,
            right: service_child(values, memory)?,
        }
    };
    while let Some(expr) = conditions.pop() {
        pattern = GraphPattern::Filter {
            expr,
            inner: service_child(pattern, memory)?,
        };
    }
    memory
        .release_vec(conditions)
        .map_err(|e| service_storage(e, memory))?;
    Ok(pattern)
}

/// Whether `expr` mentions any of `vars`, an `EXISTS` pattern's variables included.
fn mentions_any_admitted(
    expr: &purrdf_sparql_algebra::Expression,
    vars: &[Variable],
    memory: &mut crate::expr::CorrelatedMemory<'_>,
) -> Result<bool, EvalError> {
    let mentioned = crate::expr::expr_vars_admitted(expr, memory.admission_mut().workspace())?;
    Ok(vars.iter().any(|v| mentioned.contains(v)))
}

/// Whether `pattern`, below its own chain of filters, is `Join(_, values)` with `values`
/// a one-row block binding every one of its variables — so every row of `pattern` already
/// binds them to exactly the block's values. See [`sink_values_under_filters_with_memory`].
fn joins_identical_block_with_memory(
    pattern: &GraphPattern,
    values: &GraphPattern,
    memory: &mut crate::expr::CorrelatedMemory<'_>,
) -> Result<bool, EvalError> {
    let GraphPattern::Values { bindings, .. } = values else {
        return Ok(false);
    };
    if bindings.len() != 1 || bindings[0].iter().any(Option::is_none) {
        return Ok(false);
    }
    let mut cur = pattern;
    while let GraphPattern::Filter { inner, .. } = cur {
        cur = inner;
    }
    match cur {
        GraphPattern::Join { right, .. } => right
            .eq_with_memory(values, memory)
            .map_err(|e| service_storage(e, memory)),
        _ => Ok(false),
    }
}

/// See [`join_dropping_empty_values_with_memory`].
fn is_join_identity_values(pattern: &GraphPattern) -> bool {
    matches!(
        pattern,
        GraphPattern::Values { variables, bindings }
            if variables.is_empty() && bindings.len() == 1 && bindings[0].is_empty()
    )
}

/// Evaluate a `SERVICE [SILENT] name { inner }` node to the remote result bag.
///
/// The surrounding `Join` performs the federation join, so this returns only the
/// remote bindings (or the join identity for a silenced invocation).
///
/// # Errors
///
/// Without `SILENT`, the error of an invocation that did not succeed (see
/// [`invoke_service`]); with or without it, [`EvalError::Unsupported`] for a body this
/// engine refuses to forward and for a variable endpoint no solution binds (see
/// [`crate::service_endpoints`]), and the typed stack refusals.
///
/// # Under a truncation
///
/// The inner pattern is serialized and sent to the endpoint rather than evaluated here,
/// so there is no child result to lift: this node is a leaf as far as the partial-lift
/// channel is concerned. Its result is a complete bag, a typed failure, or a truncation
/// this node itself originates — from the stop signal, from the request charge, from the
/// cell ceiling, or from a governor the source reports through [`RemoteError::Governed`].
/// `SILENT` swallows none of those four.
// Out of line by design: see the thin-dispatcher invariant on `eval::eval_node`.
fn service_reaches(
    pattern: &GraphPattern,
    aggregate: bool,
    workspace: &crate::WorkspaceCapability,
) -> Result<bool, EvalError> {
    let mut frame = crate::workspace::LexicalFrame::new(workspace);
    let mut memory = purrdf_lex::allocation::Memory::new(&mut frame);
    if aggregate {
        crate::property_fn_eval::pattern_reaches_custom_aggregate_with_memory(pattern, &mut memory)
    } else {
        crate::property_fn_eval::pattern_reaches_property_function_with_memory(pattern, &mut memory)
    }
}

fn service_unsupported(message: &'static str, workspace: &crate::WorkspaceCapability) -> EvalError {
    if workspace.is_bounded() {
        match crate::RetainedDiagnostic::render(
            EvalError::UNSUPPORTED_CODE,
            &format_args!("unsupported: {message}"),
            workspace,
        ) {
            Ok(error) => EvalError::RetainedDiagnostic(error),
            Err(error) => error,
        }
    } else {
        EvalError::unsupported(message)
    }
}

#[inline(never)]
pub(crate) fn eval_service<D: DatasetView + Sync>(
    node: &GraphPattern,
    name: &NamedNodePattern,
    inner: &GraphPattern,
    silent: bool,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<Evaluated<D::Id>, EvalError> {
    // A property-function call inside a forwarded body is a HARD refusal, and it is
    // tested before anything else — before `SILENT`, before the endpoint, before any
    // charge. The body is serialized and sent as SPARQL text, and a call serializes as
    // an ordinary triple: the remote endpoint would match it against ITS data and return
    // rows that are not the relation's, with no symptom anywhere. That is not an
    // invocation that fails but one that succeeds with the wrong question, so `SILENT`
    // has nothing to say about it.
    if service_reaches(inner, false, &ctx.growth)? {
        return Err(service_unsupported(
            "a property-function call inside a SERVICE body: the call would be forwarded as an \
             ordinary triple pattern and matched against the remote endpoint's data, so the \
             relation would never be invoked and the answer would be silently wrong",
            &ctx.growth,
        ));
    }
    // A custom aggregate call inside a forwarded body is refused the same way, for the
    // same reason: `AGG(<iri>, …)` serializes as text the remote endpoint has no
    // registered meaning for, and this engine's registry — the one place the IRI is
    // actually resolved — never sees the call at all once it has been shipped away.
    if service_reaches(inner, true, &ctx.growth)? {
        return Err(service_unsupported(
            "a custom-aggregate call inside a SERVICE body: `AGG(<iri>, …)` would be forwarded as \
             text the remote endpoint has no registered meaning for, so this engine's aggregate \
             registry would never resolve the call and the answer would be silently wrong",
            &ctx.growth,
        ));
    }
    // A variable endpoint still unresolved here was not substituted by a `LATERAL` (a
    // pattern earlier in the same group), so it is answered over the endpoints an
    // enclosing group join, `OPTIONAL` or `MINUS` lists for it — or refused when none
    // does. See `crate::service_endpoints`.
    match name {
        NamedNodePattern::NamedNode(endpoint) => Ok(
            match invoke_service(endpoint.as_str(), inner, silent, ctx)? {
                Invocation::Answered(evaluated) => evaluated,
                Invocation::Silenced(record) => {
                    record.record(ctx)?;
                    Evaluated::Complete(identity_seq(&ctx.growth)?)
                }
            },
        ),
        NamedNodePattern::Variable(variable) => {
            crate::service_endpoints::eval_variable_endpoint(node, variable, silent, ctx)
        }
    }
}

/// How one `SERVICE` invocation ended, when it did not end in an error.
pub(crate) enum Invocation<I: ViewTermId> {
    /// The endpoint answered — completely, or truncated by this engine's governor.
    Answered(Evaluated<I>),
    /// The invocation did not succeed and the clause is `SILENT`: it contributes Ω0, and
    /// the consumer records this failure on the evidence.
    Silenced(AdmittedSilencedInvocation),
}

pub(crate) struct AdmittedSilencedInvocation {
    invocation: purrdf_core::SilencedInvocation,
    _endpoint: crate::WorkspaceAllocation,
    _message: crate::WorkspaceAllocation,
}

impl AdmittedSilencedInvocation {
    pub(crate) fn record<D: DatasetView + Sync>(
        self,
        ctx: &EvalCtx<'_, D>,
    ) -> Result<(), EvalError> {
        ctx.record_silenced(self.invocation)
    }
}

/// A failed invocation of `endpoint`: under `SILENT`, [`Invocation::Silenced`] carrying
/// the record of `kind` and `error`; otherwise `error`.
pub(crate) fn failed_invocation<I: ViewTermId>(
    endpoint: &str,
    kind: purrdf_core::SilencedKind,
    error: EvalError,
    silent: bool,
    workspace: &crate::WorkspaceCapability,
) -> Result<Invocation<I>, EvalError> {
    if !silent
        || matches!(
            error,
            EvalError::WorkspaceStopped
                | EvalError::WorkspaceUnpriced(_)
                | EvalError::WorkspaceBoundOverflow
                | EvalError::AllocationFailed { .. }
                | EvalError::UnstableNativeDiagnostic
        )
    {
        return Err(error);
    }
    let endpoint_admission = workspace
        .charge(u64::try_from(endpoint.len()).map_err(|_| EvalError::WorkspaceBoundOverflow)?)?;
    let (message, message_admission) =
        crate::workspace::render(workspace, &error, "SILENT service error")?;
    let invocation = purrdf_core::SilencedInvocation::new(
        purrdf_core::SilencedTarget::Service {
            endpoint: crate::workspace::string(endpoint, "SILENT service endpoint")?,
        },
        kind,
        message,
    );
    Ok(Invocation::Silenced(AdmittedSilencedInvocation {
        invocation,
        _endpoint: endpoint_admission,
        _message: message_admission,
    }))
}

/// Invoke `endpoint` with `inner` as the forwarded body.
///
/// # Errors
///
/// Without `SILENT`, [`EvalError::ServiceUnconfigured`] when no source reaches the
/// endpoint, [`EvalError::ServiceDenied`] / [`EvalError::ServiceHostDenied`] when the
/// request is refused, and [`EvalError::Remote`] when the endpoint fails; with or
/// without it, the typed stack refusals.
pub(crate) fn invoke_service<D: DatasetView + Sync>(
    endpoint: &str,
    inner: &GraphPattern,
    silent: bool,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<Invocation<D::Id>, EvalError> {
    use purrdf_core::SilencedKind;
    let workspace = ctx.growth.clone();
    let Some(source) = ctx.remote else {
        let message = NoSourceText(endpoint);
        let error = if workspace.is_bounded() {
            EvalError::RetainedDiagnostic(crate::RetainedDiagnostic::render(
                EvalError::SERVICE_UNCONFIGURED_CODE,
                &format_args!("SERVICE federation error: {message}"),
                &workspace,
            )?)
        } else {
            EvalError::remote(endpoint, RemoteError::NoSource)
        };
        return failed_invocation(
            endpoint,
            SilencedKind::Unconfigured,
            error,
            silent,
            &workspace,
        );
    };
    if let Some(tripped) = ctx.stop_check() {
        return Ok(Invocation::Answered(Evaluated::Truncated(
            Truncation::origin(
                SolutionSeq::empty(crate::eval::syntactic_schema_admitted(inner, &workspace)?),
                tripped,
            ),
        )));
    }
    if let Err(tripped) = ctx
        .charge(crate::governor::ChargePoint::RemoteRequestIssued)
        .and_then(|()| ctx.charge_amount(purrdf_core::ResourceDimension::RemoteRequests, 1))
    {
        return Ok(Invocation::Answered(Evaluated::Truncated(
            Truncation::origin(
                SolutionSeq::empty(crate::eval::syntactic_schema_admitted(inner, &workspace)?),
                tripped,
            ),
        )));
    }
    struct RequestText {
        text: String,
        _frame: crate::workspace::LexicalFrame,
    }
    let text = {
        let mut frame = crate::workspace::LexicalFrame::new(&workspace);
        let (sanitized, sanitized_live) = {
            let mut memory = purrdf_lex::allocation::Memory::new(&mut frame);
            let sanitized = sanitize_forwarded_body_with_memory(inner, &mut memory)?;
            (sanitized, memory.admitted_bytes())
        };
        let result = {
            let mut memory = purrdf_lex::allocation::Memory::resume(&mut frame, sanitized_live);
            let result = purrdf_sparql_algebra::try_pattern_to_select_query_with_memory(
                &sanitized,
                &mut memory,
            );
            drop(sanitized);
            memory.release_bytes(sanitized_live).map_err(|error| {
                memory
                    .admission_mut()
                    .storage_error(error, "SERVICE sanitized AST release")
            })?;
            result
        };
        let text = match result {
            Ok(text) => text,
            Err(purrdf_sparql_algebra::CarrierError::Storage(error)) => {
                return Err(frame.storage_error(error, "SERVICE carrier serialization"));
            }
            Err(purrdf_sparql_algebra::CarrierError::Parse(error)) => {
                // The original serializer diagnostic remains covered by frame
                // until the retained boundary has rendered it successfully.
                return Err(EvalError::RetainedDiagnostic(
                    crate::RetainedDiagnostic::render(
                        "native-sparql-query-eval",
                        &format_args!("SPARQL parse error: {error}"),
                        &workspace,
                    )?,
                ));
            }
        };
        RequestText {
            text,
            _frame: frame,
        }
    };
    let stop = ctx.stop_signal().map(Arc::clone);
    let max_intermediate_cells = ctx
        .governor_state()
        .and_then(|state| state.caller_ceiling(purrdf_core::ResourceDimension::IntermediateCells));
    let coordinates = ServiceCoordinates::of(ctx, endpoint, &text.text)?;
    let response = source.resolve_coordinated(
        ServiceRequest::new(endpoint, &text.text)
            .silent(silent)
            .with_stop(stop.as_ref())
            .with_max_intermediate_cells(max_intermediate_cells),
        workspace.clone(),
        coordinates,
    );
    let post_return_trip = ctx.stop_check();
    let error = match response {
        Ok(response) => {
            let schema = crate::eval::syntactic_schema_admitted(inner, &workspace)?;
            let discard_bindings = schema
                .vars()
                .iter()
                .all(crate::blank_scope::is_joined_blank);
            if let Some(tripped) = post_return_trip {
                let schema = VarSchema::from_vars_admitted(
                    response
                        .bindings
                        .variables
                        .iter()
                        .filter(|_| !discard_bindings)
                        .cloned(),
                    &workspace,
                )?
                .shared_admitted(&workspace)?;
                return Ok(Invocation::Answered(Evaluated::Truncated(
                    Truncation::bag_only_origin(SolutionSeq::empty(schema), tripped),
                )));
            }
            let (seq, tripped) = ingest_admitted(&response, Some(endpoint), discard_bindings, ctx)?;
            return Ok(Invocation::Answered(match tripped {
                None => Evaluated::Complete(seq),
                Some(tripped) => Evaluated::Truncated(Truncation::origin(seq, tripped)),
            }));
        }
        Err(ServiceResolutionError::Operational(error)) => return Err(error),
        Err(ServiceResolutionError::Invocation(error)) => error,
    };
    match error.error() {
        RemoteError::Governed(governor) => {
            return Ok(Invocation::Answered(Evaluated::Truncated(
                Truncation::origin(
                    SolutionSeq::empty(crate::eval::syntactic_schema_admitted(inner, &workspace)?),
                    ctx.record_trip(*governor),
                ),
            )));
        }
        RemoteError::GovernedAfterCompletion(governor) => {
            return Ok(Invocation::Answered(Evaluated::Truncated(
                Truncation::bag_only_origin(
                    SolutionSeq::empty(crate::eval::syntactic_schema_admitted(inner, &workspace)?),
                    ctx.record_trip(*governor),
                ),
            )));
        }
        RemoteError::StackExhausted(construct) => {
            return Err(EvalError::StackExhausted { construct });
        }
        RemoteError::UnknownStackFloor { construct, cause } => {
            return Err(EvalError::UnknownStackFloor {
                construct,
                cause: *cause,
            });
        }
        RemoteError::HostStackExhausted(construct) => {
            return Err(EvalError::HostStackExhausted { construct });
        }
        RemoteError::WorkspaceStopped => return Err(EvalError::WorkspaceStopped),
        RemoteError::ExchangeIdExhausted => return Err(EvalError::ExchangeIdExhausted),
        RemoteError::SourceRead(_) => {
            return Err(RetainedServiceFailure::new(endpoint, error, &workspace)?.into_eval_error());
        }
        _ => {}
    }
    if silent && let Some(tripped) = post_return_trip {
        return Ok(Invocation::Answered(Evaluated::Truncated(
            Truncation::bag_only_origin(
                SolutionSeq::empty(crate::eval::syntactic_schema_admitted(inner, &workspace)?),
                tripped,
            ),
        )));
    }
    let failure = RetainedServiceFailure::new(endpoint, error, &workspace)?;
    let kind = failure.silenced_kind();
    failed_invocation(
        endpoint,
        kind,
        failure.into_eval_error(),
        silent,
        &workspace,
    )
}

/// The join identity: a single empty-binding row. `Join(left, identity) == left`,
/// so a silenced `SERVICE SILENT` leaves the surrounding query unchanged.
pub(crate) fn identity_seq<I: ViewTermId>(
    workspace: &crate::WorkspaceCapability,
) -> Result<SolutionSeq<I>, EvalError> {
    SolutionSeq::unit_admitted(workspace)
}

/// Intern a remote result's owned [`TermValue`]s into the per-query scratch space,
/// yielding a [`SolutionSeq`] over the result schema. (Mirrors `modifier::eval_values`
/// but carries `TermValue` directly, so remote blank nodes survive — `GroundTerm`
/// has no blank-node variant.)
/// Returns the interned bag together with the governor that stopped the ingest, if one
/// did (or the stack refusal of a triple term deeper than the evaluation can hold): the `remote-row-ingested` charge point is charged per row **as it is interned**,
/// so an unbounded remote response cannot walk past the caller's ceilings by arriving
/// from outside the dataset. Charging in row order makes the ingested prefix a positional
/// prefix of the endpoint's answer, which is what lets the caller certify it.
///
/// # The cell ceiling is tested before each row is interned
///
/// A remote bag is an intermediate bag like any other, so it is measured against
/// [`ResourceDimension::IntermediateCells`](purrdf_core::ResourceDimension::IntermediateCells)
/// — and measured before the next interned row grows the local bag. Every other operator's
/// bag is bounded by data the ceiling was sized against; this one is bounded by whatever a
/// remote endpoint chose to send, which is the only bag in the evaluator an attacker (or
/// a mistake) can size directly. The source seam receives the same bound so a built-in
/// decoder can avoid constructing an over-limit owned response in the first place; this
/// check remains the mandatory backstop for injected sources.
type ResponseBlanks = crate::AdmittedMap<
    purrdf_core::BlankScope,
    crate::AdmittedMap<purrdf_lex::allocation::SharedText, purrdf_lex::allocation::SharedText>,
>;

/// Carry the original copied cell plus every new remap allocation to scratch.
fn response_blank_value_admitted<D: DatasetView + Sync>(
    value: crate::WorkspaceTerm,
    blanks: &mut ResponseBlanks,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<Option<crate::WorkspaceTerm>, EvalError> {
    let workspace = ctx.growth.clone();
    let mut frame = crate::workspace::LexicalFrame::new(&workspace);
    let mut has_blanks = false;
    let visited = {
        let mut memory = purrdf_lex::allocation::Memory::new(&mut frame);
        value
            .visit_blank_identities_with_memory(
                |label, scope, _| {
                    has_blanks = true;
                    let answer = (|| {
                        if blanks.get(&scope).is_none() {
                            blanks.insert_admitted(
                                scope,
                                crate::AdmittedMap::default(),
                                &workspace,
                            )?;
                        }
                        let labels = blanks.get_mut(&scope).expect("response scope inserted");
                        if !labels.contains_key(label) {
                            let Some(fresh) = ctx.try_mint_blank_text("service")? else {
                                return Ok(false);
                            };
                            let key = workspace.authored_text(&label)?;
                            labels.insert_admitted(key, fresh, &workspace)?;
                        }
                        Ok::<_, EvalError>(true)
                    })();
                    match answer {
                        Ok(true) => core::ops::ControlFlow::Continue(()),
                        Ok(false) => core::ops::ControlFlow::Break(Ok(())),
                        Err(error) => core::ops::ControlFlow::Break(Err(error)),
                    }
                },
                &mut memory,
            )
            .map_err(|error| {
                memory
                    .admission_mut()
                    .storage_error(error, "remote blank identity walk")
            })?
    };
    if let core::ops::ControlFlow::Break(aborted) = visited {
        aborted?;
        return Ok(None);
    }
    if !has_blanks {
        return Ok(Some(value));
    }
    let original_bytes = value.layout(&workspace)?.bytes;
    let (value, mut original) = value.into_parts();
    let mapped = {
        let mut memory = purrdf_lex::allocation::Memory::resume(&mut frame, 0);
        value.try_fold_owned_with_memory(
            |term, memory| Ok::<_, EvalError>(match term {
                TermValue::Blank { label, scope } => {
                    let fresh = blanks.get(&scope).and_then(|labels| labels.get(label.as_str())).expect("identity visitor registered each response blank");
                    let label = memory.string(fresh.as_str()).map_err(|error| memory.admission_mut().storage_error(error, "remote remapped blank label"))?;
                    TermValue::Blank { label, scope: purrdf_core::BlankScope::DEFAULT }
                }
                TermValue::Literal { lexical_form, datatype, language, direction } => {
                    let rewritten = purrdf_core::cdt_blank::rewrite_cdt_blank_terms_with_memory(&lexical_form, &datatype, &mut |token, memory| {
                        use purrdf_core::blank_label::{LabelAlphabet, decode_blank_label_with_memory, encode_blank_label_with_memory};
                        let (label, scope) = decode_blank_label_with_memory(token, LabelAlphabet::BlankNodeLabel, memory)?;
                        let fresh = blanks.get(&scope).and_then(|labels| labels.get(label.as_ref())).expect("identity visitor registered each embedded response blank");
                        let encoded = encode_blank_label_with_memory(fresh.as_str(), purrdf_core::BlankScope::DEFAULT, LabelAlphabet::BlankNodeLabel, memory)?;
                        let replacement = memory.format(&format_args!("_:{encoded}"))?;
                        if let std::borrow::Cow::Owned(encoded) = encoded { memory.release_string(encoded)?; }
                        if let std::borrow::Cow::Owned(label) = label { memory.release_string(label)?; }
                        Ok(Some(replacement))
                    }, memory).map_err(|error| memory.admission_mut().storage_error(error, "remote composite blank remapping"))?;
                    let lexical_form = match rewritten { std::borrow::Cow::Borrowed(_) => lexical_form, std::borrow::Cow::Owned(rewritten) => rewritten };
                    TermValue::Literal { lexical_form, datatype, language, direction }
                }
                term => term,
            }),
            |s, p, o, memory| {
                let mut boxed = |term| {
                    memory.add_bytes(std::alloc::Layout::new::<TermValue>().size()).map_err(|error| memory.admission_mut().storage_error(error, "remote triple component"))?;
                    purrdf_core::small::try_boxed(term).map(purrdf_core::TermBox::from).map_err(|_| EvalError::AllocationFailed { construct: "remote remapped triple component" })
                };
                Ok(TermValue::Triple { s: boxed(s)?, p: boxed(p)?, o: boxed(o)? })
            }, &mut memory,
        ).map_err(|error| match error { purrdf_core::OwnedTermFoldError::Visitor(error) => error, purrdf_core::OwnedTermFoldError::Storage(error) => memory.admission_mut().storage_error(error, "remote owned term fold") })?
    };
    // Every new byte was admitted by frame before allocation. Transfer its
    // original live total while the mapped payload and both old grants survive.
    let total = original_bytes
        .checked_add(
            u64::try_from(frame.admitted_bytes()).map_err(|_| EvalError::WorkspaceBoundOverflow)?,
        )
        .ok_or(EvalError::WorkspaceBoundOverflow)?;
    original.resize(total)?;
    drop(frame);
    Ok(Some(crate::WorkspaceTerm::new(mapped, original)))
}

/// Reclassify an error raised by a forwarded in-memory evaluation for the resolver seam.
///
/// Everything the inner evaluation can fail with is, from the OUTER query's point of view,
/// this endpoint failing to produce a decodable answer — with these exceptions. A nested
/// `SERVICE` clause resolved through the same (gated) resolver raises
/// [`EvalError::ServiceDenied`] (a withheld catalog capability) or
/// [`EvalError::ServiceHostDenied`] (the host's own refusal, no capability to name); each
/// crosses back as its own [`RemoteError`] variant, so `eval_service` reports — or, under
/// `SILENT`, records — the denial it was, with the same wording at every depth. A stack
/// refusal crosses back as the stack refusal it was, which no `SILENT` swallows.
fn remote_error_for(error: EvalError) -> RemoteError {
    classify_forwarded(error).unwrap_or_else(|other| RemoteError::Forwarded(Box::new(other)))
}

/// The classification of [`remote_error_for`] without the catch-all: the evaluation
/// failure returns unchanged when it is not one of the kinds that cross the seam as
/// their own [`RemoteError`] variant, so a caller admits the box it needs.
fn classify_forwarded(error: EvalError) -> Result<RemoteError, EvalError> {
    Ok(match error {
        EvalError::ServiceDenied(denial) => RemoteError::Denied(denial),
        EvalError::ServiceHostDenied { endpoint, message } => {
            RemoteError::HostDenied { endpoint, message }
        }
        EvalError::ServiceHostFault { endpoint, message } => {
            RemoteError::HostFault { endpoint, message }
        }
        EvalError::SourceRead(message) => RemoteError::SourceRead(message),
        EvalError::WorkspaceStopped => RemoteError::WorkspaceStopped,
        EvalError::ExchangeIdExhausted => RemoteError::ExchangeIdExhausted,
        EvalError::StackExhausted { construct } => RemoteError::StackExhausted(construct),
        EvalError::UnknownStackFloor { construct, cause } => {
            RemoteError::UnknownStackFloor { construct, cause }
        }
        EvalError::HostStackExhausted { construct } => RemoteError::HostStackExhausted(construct),
        other => return Err(other),
    })
}

/// Classify a forwarded evaluation failure as an invocation failure under one frame,
/// which admits the classification box before it is allocated.
///
/// # Errors
/// The original admission or allocation refusal, operational and never silenced.
fn forwarded_invocation(
    error: EvalError,
    workspace: &crate::WorkspaceCapability,
) -> Result<ServiceResolutionError, EvalError> {
    let mut frame = crate::workspace::LexicalFrame::new(workspace);
    let remote = match classify_forwarded(error) {
        Ok(remote) => remote,
        Err(other) => {
            let boxed = purrdf_lex::allocation::Memory::new(&mut frame).boxed(other);
            RemoteError::Forwarded(
                boxed.map_err(|cause| frame.storage_error(cause, "forwarded SERVICE failure"))?,
            )
        }
    };
    Ok(ServiceResolutionError::Invocation(
        AdmittedRemoteError::native(remote, frame)?,
    ))
}

/// Evaluate `request`'s forwarded query against the in-memory `dataset`, resolving any
/// `SERVICE` nested inside the forwarded body through `nested`.
///
/// The engine half of [`InProcessServiceResolver`](crate::service::InProcessServiceResolver).
/// `nested` is that resolver itself, which is what keeps a nested `SERVICE` subject to the
/// same capability gate as the outer one: threading a bare dataset map instead would let a
/// nested clause reach an endpoint the catalog refuses at the top level.
pub(crate) fn build_error(
    error: ServiceBuildError,
    mut frame: crate::workspace::LexicalFrame,
) -> ServiceResolutionError {
    if let Some(error) = frame.take_failure() {
        return ServiceResolutionError::Operational(error);
    }
    match error {
        ServiceBuildError::Operational(error) => ServiceResolutionError::Operational(error),
        ServiceBuildError::Storage(error) => {
            ServiceResolutionError::Operational(frame.storage_error(error, "SERVICE producer"))
        }
        ServiceBuildError::Remote(error) => match AdmittedRemoteError::native(error, frame) {
            Ok(error) => ServiceResolutionError::Invocation(error),
            Err(error) => ServiceResolutionError::Operational(error),
        },
    }
}

macro_rules! resident_service_resolve {
    ($(#[$meta:meta])*) => {
        $(#[$meta])*
        fn resolve(&self, request: ServiceRequest<'_>) -> Result<ResolvedBindings, RemoteError> {
            crate::remote::resident_resolution(
                self.resolve_admitted(request, crate::WorkspaceCapability::resident()),
            )
        }
    };
}
pub(crate) use resident_service_resolve;

pub(crate) fn resident_resolution(
    result: Result<AdmittedResolvedBindings, ServiceResolutionError>,
) -> Result<ResolvedBindings, RemoteError> {
    match result {
        Ok(response) => Ok(response
            .try_into_resident()
            .expect("resident response must retain only resident grants")),
        Err(ServiceResolutionError::Invocation(error)) => {
            Err(error.into_resident().expect("resident invocation error"))
        }
        Err(ServiceResolutionError::Operational(error)) => Err(remote_error_for(error)),
    }
}

pub(crate) fn invocation_error(
    error: RemoteError,
    workspace: &crate::WorkspaceCapability,
) -> Result<ServiceResolutionError, EvalError> {
    Ok(ServiceResolutionError::Invocation(
        AdmittedRemoteError::native(error, crate::workspace::LexicalFrame::new(workspace))?,
    ))
}

fn service_evaluation_error(
    error: crate::engine::EvaluationFailure,
    workspace: &crate::WorkspaceCapability,
) -> ServiceResolutionError {
    match error {
        crate::engine::EvaluationFailure::Evaluation(EvalError::RetainedServiceFailure(error))
            if matches!(
                error.error.error(),
                RemoteError::Denied(_)
                    | RemoteError::HostDenied { .. }
                    | RemoteError::HostFault { .. }
            ) =>
        {
            ServiceResolutionError::Invocation(error.error)
        }
        crate::engine::EvaluationFailure::Evaluation(
            error @ (EvalError::ServiceDenied(_)
            | EvalError::ServiceHostDenied { .. }
            | EvalError::ServiceHostFault { .. }),
        ) if !workspace.is_bounded() => {
            // Resident forwarded evaluation exposes the original typed variants.
            // Move their original payloads back through the resolver seam;
            // rendering here would erase denial/fault identity and inner endpoint.
            match forwarded_invocation(error, workspace) {
                Ok(error) => error,
                Err(error) => ServiceResolutionError::Operational(error),
            }
        }
        crate::engine::EvaluationFailure::Evaluation(error)
            if error
                .diagnostic_code()
                .is_some_and(EvalError::diagnostic_requires_propagation) =>
        {
            ServiceResolutionError::Operational(error)
        }
        other => {
            // Every arm keeps the forwarded body's own failure, code, location and native
            // cause included, rather than its rendering.
            let forwarded = match other {
                crate::engine::EvaluationFailure::Diagnostic(_) if workspace.is_bounded() => {
                    Err(EvalError::WorkspaceUnpriced(
                        "raw SERVICE diagnostic without its original producer grant",
                    ))
                }
                crate::engine::EvaluationFailure::Diagnostic(error) => {
                    crate::RetainedDiagnostic::resident(error).map(EvalError::RetainedDiagnostic)
                }
                crate::engine::EvaluationFailure::RetainedDiagnostic(error) => {
                    Ok(EvalError::RetainedDiagnostic(error))
                }
                crate::engine::EvaluationFailure::Evaluation(error) => Ok(error),
            };
            match forwarded.and_then(|error| forwarded_invocation(error, workspace)) {
                Ok(error) => error,
                Err(error) => ServiceResolutionError::Operational(error),
            }
        }
    }
}

fn ingest_admitted<D: DatasetView + Sync>(
    resolved: &AdmittedResolvedBindings,
    endpoint: Option<&str>,
    discard_bindings: bool,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<(SolutionSeq<D::Id>, Option<TrippedGovernor>), EvalError> {
    let response = resolved.bindings();
    let evidence_input = ctx.evidence_input.clone();
    let service_scope = match (&evidence_input, endpoint) {
        (Some(input), Some(endpoint)) => {
            let scope = input.service_scope(endpoint, &ctx.growth)?;
            let search = ctx
                .evidence_search
                .as_mut()
                .and_then(|frames| frames.as_mut_slice().last_mut())
                .ok_or_else(|| {
                    EvalError::internal("SERVICE has no original evidence search frame")
                })?;
            *search = search.combine(
                &scope,
                purrdf_core::evidence::EvidenceCombination::Conjunction,
            )?;
            Some(scope)
        }
        _ => None,
    };
    let schema = VarSchema::from_vars_admitted(
        response
            .variables
            .iter()
            .filter(|_| !discard_bindings)
            .cloned(),
        &ctx.growth,
    )?
    .shared_admitted(&ctx.growth)?;
    let ingest = crate::row_ingest::GovernedRowIngest::new(
        ctx,
        schema.len(),
        Some(crate::governor::ChargePoint::RemoteRowIngested),
    );
    let mut rows = crate::solution::RowsBuilder::from_storage(
        crate::AdmittedVec::with_capacity(ingest.capacity_for(response.rows.len()), &ctx.growth)?,
        &ctx.growth,
    );
    let mut blanks = ResponseBlanks::default();
    let mut tripped = None;
    'bindings: for (position, binding) in response.rows.iter().enumerate() {
        match ingest.admit(ctx, rows.len()) {
            crate::row_ingest::IngestVerdict::Abandoned(governor) => {
                tripped = governor;
                break;
            }
            crate::row_ingest::IngestVerdict::Admitted => {}
        }
        let mut cells =
            crate::AdmittedVec::with_capacity(binding.len().min(schema.len()), &ctx.growth)?;
        for value in binding.iter().take(schema.len()) {
            let value = match value {
                None => None,
                Some(value) => {
                    let value = ctx.growth.clone_term(value)?;
                    let Some(value) = response_blank_value_admitted(value, &mut blanks, ctx)?
                    else {
                        tripped = ctx.expression_barrier.observed();
                        break 'bindings;
                    };
                    Some(value)
                }
            };
            cells.push(value)?;
        }
        let row = ingest.intern_row(ctx, cells)?;
        let row = match (&evidence_input, endpoint, &service_scope) {
            (Some(input), Some(endpoint), Some(scope)) => {
                let evidence = input.service_row(
                    endpoint,
                    position,
                    &response.variables,
                    binding,
                    &ctx.growth,
                )?;
                row.with_evidence(
                    evidence.combine(
                        scope,
                        purrdf_core::evidence::EvidenceCombination::Conjunction,
                    )?,
                    &ctx.growth,
                )?
            }
            _ => row,
        };
        rows.push_row(row)?;
    }
    if tripped.is_none()
        && let Some(attempted) = response.cell_limit_exceeded_at
    {
        tripped = ctx.observe_cell_count(attempted).err();
    }
    Ok((
        SolutionSeq {
            schema,
            rows: rows.finish()?,
        },
        tripped,
    ))
}

#[cfg(test)]
fn ingest<D: DatasetView + Sync>(
    resolved: ResolvedBindings,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<(SolutionSeq<D::Id>, Option<TrippedGovernor>), EvalError> {
    assert!(
        !ctx.growth.is_bounded(),
        "caller-owned fixtures are resident only"
    );
    let response = AdmittedResolvedBindings {
        bindings: resolved,
        term_owners: crate::AdmittedVec::new(&ctx.growth),
        storage: ServiceStorage::Native(crate::workspace::LexicalFrame::new(&ctx.growth)),
    };
    ingest_admitted(&response, None, false, ctx)
}

/// The same native parser, blank-scope and normalization producers, sharing the
/// calling query's original capability through output and every error path.
pub(crate) fn evaluate_in_memory_admitted(
    dataset: &RdfDataset,
    request: ServiceRequest<'_>,
    nested: &(dyn ServiceResolver + Sync),
    workspace: &crate::WorkspaceCapability,
    coordinates: Option<ServiceCoordinates<'_>>,
) -> Result<AdmittedResolvedBindings, ServiceResolutionError> {
    use crate::workspace::LexicalFrame;
    use purrdf_lex::allocation::Memory;
    let parsed = crate::engine::parse_admitted_query(
        request.query_text,
        &purrdf_sparql_algebra::ParserOptions::default(),
        None,
        &[],
        workspace,
    )
    .map_err(|error| service_evaluation_error(error, workspace))?;
    struct QueryOwner {
        query: purrdf_sparql_algebra::Query,
        frame: LexicalFrame,
    }
    let (query, allocation, live) = parsed.into_parts();
    let mut owner = QueryOwner {
        query,
        frame: LexicalFrame::from_allocation(workspace, allocation, live),
    };
    {
        let mut memory = Memory::resume(&mut owner.frame, live);
        let prepared = crate::property_fn_plan::plan_query_with_memory(
            &owner.query,
            &crate::property_fn::PropertyFunctionRegistry::EMPTY,
            &crate::agg_fn::AggregateRegistry::EMPTY,
            &[],
            &mut memory,
        )
        .map_err(|error| service_evaluation_error(error, workspace))?;
        if let Some(prepared) = prepared {
            owner.query = prepared;
            memory.release_bytes(live).map_err(|error| {
                memory
                    .admission_mut()
                    .storage_error(error, "SERVICE old parsed query")
            })?;
        }
    }
    // A request the evaluator dispatched carries the calling execution's coordinates,
    // and the forwarded query evaluates under them with no host read. A request a host
    // hands the resolver directly has no calling execution, so it is a query of its
    // own and samples the host as any query without supplied inputs does.
    let mut ctx = EvalCtx::new_admitted(dataset, workspace, || match coordinates {
        Some(coordinates) => Ok((
            crate::engine::prepare_coordinate_now(Some(coordinates.now()), workspace)?,
            coordinates.entropy_seed(),
        )),
        None => Ok((
            purrdf_xsd::XsdValue::DateTime(crate::clock::wall_clock_now()?),
            crate::clock::entropy_seed()?,
        )),
    })?
    .with_remote(nested);
    ctx.growth = workspace.clone();
    if request.stop.is_some() || request.max_intermediate_cells.is_some() {
        let mut governors = QueryGovernors::UNBOUNDED;
        if let Some(stop) = request.stop {
            governors = governors.with_stop_signal(Arc::clone(stop));
        }
        if let Some(cells) = request.max_intermediate_cells {
            governors = governors.with_max_intermediate_cells(cells);
        }
        let state = crate::workspace::SharedWorkspace::new_admitted(
            GovernorState::new(&governors),
            workspace,
        )?;
        ctx = ctx.with_governor_owner(state);
    }
    let outcome = crate::eval::evaluate_query_evaluated(&owner.query, &mut ctx)
        .map_err(|error| service_evaluation_error(error.into(), workspace))?;
    // Query destruction precedes its ORIGINAL frame release, including failed
    // output publication. Intrinsic leaf grants are independently shared.
    // Keep the query carrier alive through context caches and response publication.
    match outcome {
        EvaluatedOutcome::Complete(Outcome::Solutions(seq)) => {
            let mut frame = LexicalFrame::new(workspace);
            let mut owners = crate::AdmittedVec::new(workspace);
            let bindings = {
                let mut memory = Memory::new(&mut frame);
                let mut variables = Vec::new();
                for variable in seq.schema.vars() {
                    memory
                        .push(&mut variables, variable.clone())
                        .map_err(|error| {
                            memory
                                .admission_mut()
                                .storage_error(error, "SERVICE response variables")
                        })?;
                }
                let mut rows = Vec::new();
                for row in &seq.rows {
                    let mut cells = Vec::new();
                    memory
                        .reserve(&mut cells, variables.len())
                        .map_err(|error| {
                            memory
                                .admission_mut()
                                .storage_error(error, "SERVICE response row")
                        })?;
                    for cell in row.iter().take(variables.len()) {
                        let value = match cell {
                            None => None,
                            Some(term) => {
                                let value = ctx.scratch.try_owned_value_of(
                                    ctx.dataset,
                                    *term,
                                    workspace,
                                    |error| match error {},
                                )?;
                                owners.reserve_next()?;
                                let (value, allocation) = value.into_parts();
                                // The vector is pre-reserved before detaching the
                                // payload: the original guard cannot be lost here.
                                owners.push(allocation)?;
                                Some(value)
                            }
                        };
                        cells.push(value);
                    }
                    memory.push(&mut rows, cells).map_err(|error| {
                        memory
                            .admission_mut()
                            .storage_error(error, "SERVICE response bag")
                    })?;
                }
                ResolvedBindings {
                    variables,
                    rows,
                    cell_limit_exceeded_at: None,
                }
            };
            Ok(AdmittedResolvedBindings {
                bindings,
                term_owners: owners,
                storage: ServiceStorage::Native(frame),
            })
        }
        EvaluatedOutcome::Complete(_) => Err(ServiceResolutionError::Invocation(
            AdmittedRemoteError::message(
                purrdf_core::SilencedKind::Decode,
                "SERVICE expects a SELECT query",
                workspace,
            )?,
        )),
        EvaluatedOutcome::Truncated {
            outcome: Outcome::Solutions(seq),
            certificate,
        } if matches!(
            certificate.tripped(),
            TrippedGovernor::Budget {
                dimension: purrdf_core::ResourceDimension::IntermediateCells,
                ..
            }
        ) =>
        {
            let attempted = match certificate.tripped() {
                TrippedGovernor::Budget { consumed, .. } => Some(consumed),
                _ => None,
            };
            AdmittedResolvedBindings::try_build(workspace, |memory| {
                let variables = memory.collect(seq.schema.vars().iter().cloned())?;
                Ok(ResolvedBindings {
                    variables,
                    rows: Vec::new(),
                    cell_limit_exceeded_at: attempted,
                })
            })
        }
        EvaluatedOutcome::Truncated { certificate, .. } => Err(invocation_error(
            RemoteError::Governed(certificate.tripped()),
            workspace,
        )?),
    }
}

// Resident oracle doors delegate the production native bodies; none is used
// by a bounded query or opaque resolver.
#[cfg(test)]
fn ground_term_has_blank_node(term: &GroundTerm) -> bool {
    ground_term_has_blank_node_with_memory(
        term,
        &mut purrdf_lex::allocation::Memory::new(&mut crate::workspace::LexicalFrame::new(
            &crate::WorkspaceCapability::resident(),
        )),
    )
    .expect("resident ground blank walk")
}
#[cfg(test)]
fn strip_blank_columns(
    variables: &[Variable],
    bindings: &[Vec<Option<GroundTerm>>],
) -> (Vec<Variable>, Vec<Vec<Option<GroundTerm>>>) {
    strip_blank_columns_with_memory(
        variables,
        bindings,
        &mut purrdf_lex::allocation::Memory::new(&mut crate::workspace::LexicalFrame::new(
            &crate::WorkspaceCapability::resident(),
        )),
    )
    .expect("resident blank column stripping")
}
#[cfg(test)]
fn join_dropping_empty_values(left: GraphPattern, right: GraphPattern) -> GraphPattern {
    join_dropping_empty_values_with_memory(
        left,
        right,
        &mut purrdf_lex::allocation::Memory::new(&mut crate::workspace::LexicalFrame::new(
            &crate::WorkspaceCapability::resident(),
        )),
    )
    .expect("resident SERVICE join sanitization")
}
#[cfg(test)]
pub(crate) fn evaluate_in_memory(
    dataset: &RdfDataset,
    request: ServiceRequest<'_>,
    nested: &(dyn ServiceResolver + Sync),
) -> Result<ResolvedBindings, RemoteError> {
    resident_resolution(evaluate_in_memory_admitted(
        dataset,
        request,
        nested,
        &crate::WorkspaceCapability::resident(),
        None,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NativeSparqlEngine;
    use crate::governor::WallDeadline;
    use crate::remote_http::{
        HttpExchangeRequest, HttpFailure, HttpOutcome, HttpRemoteQuerySource, HttpResponse,
        HttpStatus,
    };
    use crate::service::InProcessServiceResolver;
    use purrdf_core::{
        BlankScope, RdfDatasetBuilder, RdfLiteral, ResourceDimension, SparqlEngine, SparqlRequest,
        SparqlResult, StopCause,
    };
    use purrdf_sparql_algebra::Child;
    use purrdf_sparql_algebra::{
        BlankNode, GroundTerm, GroundTriple, NamedNode, TermPattern, TriplePattern,
    };
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    /// A forwarded body's refusal reaches the outer query as the body's own diagnostic,
    /// code and message intact, not as decode text; a resource refusal propagates instead.
    #[test]
    fn a_forwarded_body_refusal_keeps_its_diagnostic() {
        let workspace = crate::WorkspaceCapability::resident();
        let body_refusal =
            || purrdf_core::RdfDiagnostic::error("example-body-refusal", "the body was refused");
        // A body parse arrives retained; a bare diagnostic is retained on the way in. Both
        // forms keep the body's code and message through the forwarded failure.
        let retained = crate::RetainedDiagnostic::resident(body_refusal())
            .expect("a resident diagnostic is admitted");
        for failure in [
            crate::engine::EvaluationFailure::Diagnostic(body_refusal()),
            crate::engine::EvaluationFailure::RetainedDiagnostic(retained),
        ] {
            let refused = service_evaluation_error(failure, &workspace);
            let ServiceResolutionError::Invocation(admitted) = refused else {
                panic!("a forwarded diagnostic is an invocation failure: {refused}");
            };
            let RemoteError::Forwarded(error) = admitted.error() else {
                panic!("expected the forwarded failure, got {:?}", admitted.error());
            };
            let EvalError::RetainedDiagnostic(diagnostic) = &**error else {
                panic!("expected the body's diagnostic, got {error:?}");
            };
            assert_eq!(diagnostic.code, "example-body-refusal");
            assert_eq!(diagnostic.message, "the body was refused");
        }

        // A resource refusal of the outer workspace is never a forwarded decode failure:
        // it propagates as an operational error that SILENT cannot swallow.
        let resource = service_evaluation_error(
            crate::engine::EvaluationFailure::Evaluation(EvalError::WorkspaceBoundOverflow),
            &workspace,
        );
        assert!(
            matches!(
                resource,
                ServiceResolutionError::Operational(EvalError::WorkspaceBoundOverflow)
            ),
            "a resource refusal must propagate: {resource}"
        );
    }

    /// A host that answers each exchange with `answer`'s body as a `200` response.
    fn answer_with(
        answer: impl for<'a> Fn(HttpExchangeRequest<'a>) -> Result<Vec<u8>, HttpFailure>,
    ) -> impl for<'a> Fn(HttpExchangeRequest<'a>) -> Result<HttpOutcome, HttpFailure> {
        move |request| {
            answer(request)
                .map(|body| HttpOutcome::Response(HttpResponse::new(HttpStatus::OK, body)))
        }
    }

    /// The SPARQL query text a `SERVICE` exchange carries as its body.
    fn query_text<'a>(request: &HttpExchangeRequest<'a>) -> &'a str {
        std::str::from_utf8(request.body).expect("a SERVICE body is the query text")
    }

    /// `:a :knows :x`, `:a :knows :y` (the local graph).
    fn local() -> Arc<RdfDataset> {
        let mut b = RdfDatasetBuilder::new();
        let knows = b.intern_iri("http://example.org/knows").unwrap();
        let a = b.intern_iri("http://example.org/a").unwrap();
        let x = b.intern_iri("http://example.org/x").unwrap();
        let y = b.intern_iri("http://example.org/y").unwrap();
        b.push_quad(a, knows, x, None).unwrap();
        b.push_quad(a, knows, y, None).unwrap();
        b.freeze().expect("freeze")
    }

    /// `:x :name "X"` (the remote endpoint graph) — only :x has a name.
    fn endpoint() -> Arc<RdfDataset> {
        let mut b = RdfDatasetBuilder::new();
        let name = b.intern_iri("http://example.org/name").unwrap();
        let x = b.intern_iri("http://example.org/x").unwrap();
        let xn = b.intern_literal(RdfLiteral::simple("X")).unwrap();
        b.push_quad(x, name, xn, None).unwrap();
        b.freeze().expect("freeze")
    }

    fn run_with_source(
        ds: &Arc<RdfDataset>,
        source: &(dyn ServiceResolver + Sync),
        query: &str,
    ) -> Result<SparqlResult, EvalError> {
        use crate::eval::evaluate_query;
        let parsed = purrdf_sparql_algebra::SparqlParser::new()
            .parse_query(query)
            .expect("parse");
        let mut ctx = EvalCtx::new(ds).with_remote(source);
        let outcome = evaluate_query(&parsed, &mut ctx)?;
        Ok(match outcome {
            Outcome::Solutions(seq) => {
                let (variables, rows) = materialize_solutions(&seq, &ctx)?;
                let aux = ctx.constructed_dataset(&rows)?;
                SparqlResult::Solutions {
                    variables,
                    rows,
                    aux,
                }
            }
            Outcome::Boolean(b) => SparqlResult::Boolean(b),
            Outcome::Graph(g) => SparqlResult::Graph(g),
        })
    }

    /// [`run_with_source`] under a metering governor, with `source` optional, returning
    /// the silenced invocations the evidence records beside the result.
    fn run_recorded(
        ds: &Arc<RdfDataset>,
        source: Option<&(dyn ServiceResolver + Sync)>,
        query: &str,
    ) -> (
        Result<SparqlResult, EvalError>,
        purrdf_core::SilencedEvidence,
    ) {
        use crate::eval::evaluate_query;
        let parsed = purrdf_sparql_algebra::SparqlParser::new()
            .parse_query(query)
            .expect("parse");
        let state = Arc::new(GovernorState::new(&QueryGovernors::METERED));
        let mut ctx = EvalCtx::new(ds).with_governors(Arc::clone(&state));
        if let Some(source) = source {
            ctx = ctx.with_remote(source);
        }
        let result = evaluate_query(&parsed, &mut ctx).and_then(|outcome| {
            Ok(match outcome {
                Outcome::Solutions(seq) => {
                    let (variables, rows) = materialize_solutions(&seq, &ctx)?;
                    let aux = ctx.constructed_dataset(&rows)?;
                    SparqlResult::Solutions {
                        variables,
                        rows,
                        aux,
                    }
                }
                Outcome::Boolean(b) => SparqlResult::Boolean(b),
                Outcome::Graph(g) => SparqlResult::Graph(g),
            })
        });
        (result, state.evidence().silenced)
    }

    /// Each record as `(endpoint, kind label)`.
    fn kinds(records: &[purrdf_core::SilencedInvocation]) -> Vec<(String, &'static str)> {
        records
            .iter()
            .map(|record| (record.target.name().to_owned(), record.kind.label()))
            .collect()
    }

    fn row_strings(result: &SparqlResult) -> Vec<Vec<String>> {
        match result {
            SparqlResult::Solutions { rows, .. } => {
                let mut out: Vec<Vec<String>> = rows
                    .iter()
                    .map(|r| {
                        r.iter()
                            .map(|c| match c {
                                None => "UNBOUND".to_owned(),
                                Some(TermValue::Iri(i)) => format!("<{i}>"),
                                Some(TermValue::Literal { lexical_form, .. }) => {
                                    lexical_form.clone()
                                }
                                Some(_) => "other".to_owned(),
                            })
                            .collect()
                    })
                    .collect();
                out.sort();
                out
            }
            other => panic!("expected solutions, got {other:?}"),
        }
    }

    #[test]
    fn service_joins_remote_bindings_on_shared_var() {
        let source =
            InProcessServiceResolver::new().with_endpoint("http://example.org/ep", endpoint());
        let result = run_with_source(
            &local(),
            &source,
            "SELECT ?s ?o ?n WHERE { ?s <http://example.org/knows> ?o \
             SERVICE <http://example.org/ep> { ?o <http://example.org/name> ?n } }",
        )
        .expect("query");
        // Only ?o = :x has a remote name → exactly one joined row.
        assert_eq!(
            row_strings(&result),
            vec![vec![
                "<http://example.org/a>".to_owned(),
                "<http://example.org/x>".to_owned(),
                "X".to_owned()
            ]]
        );
    }

    #[test]
    fn service_silent_unknown_endpoint_is_a_noop() {
        // SILENT against an endpoint the configured source cannot reach (a transport
        // failure, not a missing source) → identity → all left rows kept.
        let source = InProcessServiceResolver::new(); // no endpoints registered
        let result = run_with_source(
            &local(),
            &source,
            "SELECT ?s ?o WHERE { ?s <http://example.org/knows> ?o \
             SERVICE SILENT <http://example.org/missing> { ?o <http://example.org/name> ?n } }",
        )
        .expect("query");
        assert_eq!(
            row_strings(&result),
            vec![
                vec![
                    "<http://example.org/a>".to_owned(),
                    "<http://example.org/x>".to_owned()
                ],
                vec![
                    "<http://example.org/a>".to_owned(),
                    "<http://example.org/y>".to_owned()
                ],
            ]
        );
    }

    // ── `RemoteError::HostDenied`: a raw host policy refusal, no catalog capability ────

    #[test]
    fn a_host_denial_nested_inside_a_forwarded_body_reaches_the_outer_seam_intact() {
        const OUTER_EP: &str = "http://example.org/ep/outer";
        const INNER_EP: &str = "http://example.org/ep/inner";

        /// Forwards `OUTER_EP`'s body in-process (so the nested `SERVICE <INNER_EP>`
        /// inside it is resolved through `self` again, exactly as
        /// [`InProcessServiceResolver`] routes a nested clause), and refuses `INNER_EP`
        /// itself with a raw host-policy denial — no catalog capability to name, the
        /// shape [`RemoteError::HostDenied`] exists for.
        struct DenyingInner;
        impl ServiceResolver for DenyingInner {
            fn resolve(
                &self,
                request: ServiceRequest<'_>,
            ) -> Result<ResolvedBindings, RemoteError> {
                if request.endpoint == INNER_EP {
                    return Err(RemoteError::HostDenied {
                        endpoint: request.endpoint.to_owned(),
                        message: "tenant blocked".to_owned(),
                    });
                }
                evaluate_in_memory(&local(), request, &Self)
            }
        }

        let query = |silent: &str| {
            format!(
                "SELECT ?n WHERE {{ SERVICE {silent}<{OUTER_EP}> {{ \
                 SERVICE <{INNER_EP}> {{ ?x <http://example.org/name> ?n }} }} }}"
            )
        };
        // Without SILENT the nested host denial arrives intact, naming the inner endpoint
        // and the host's own words, never a catalog capability.
        let err = run_with_source(&local(), &DenyingInner, &query(""))
            .expect_err("a nested host denial is an error without SILENT");
        let message = err.to_string();
        assert!(
            message.contains("the host denied the request: tenant blocked"),
            "{message}"
        );
        assert!(!message.contains("withholds"), "{message}");
        match err {
            EvalError::ServiceHostDenied { endpoint, .. } => assert_eq!(endpoint, INNER_EP),
            other => panic!("expected ServiceHostDenied, got {other:?}"),
        }

        // With SILENT on the outer clause the invocation failed, so it is Ω0 — one row,
        // `?n` unbound — and the evidence records the outer endpoint as refused by the
        // host, carrying the nested denial's own words.
        let (result, silenced) = run_recorded(&local(), Some(&DenyingInner), &query("SILENT "));
        assert_eq!(
            row_strings(&result.expect("SILENT answers Ω0")),
            vec![vec!["UNBOUND".to_owned()]]
        );
        assert_eq!(kinds(&silenced), [(OUTER_EP.to_owned(), "host-denied")]);
        assert!(
            silenced[0].message.contains("tenant blocked"),
            "{silenced:?}"
        );

        // The neighbouring VALID case: the identical nested shape, but the inner
        // endpoint answers instead of being denied — proving the outcomes above are about
        // the denial, not about nested `SERVICE` never working through this resolver.
        struct BothForward;
        impl ServiceResolver for BothForward {
            fn resolve(
                &self,
                request: ServiceRequest<'_>,
            ) -> Result<ResolvedBindings, RemoteError> {
                let ds = if request.endpoint == INNER_EP {
                    endpoint()
                } else {
                    local()
                };
                evaluate_in_memory(&ds, request, &Self)
            }
        }
        let (result, silenced) = run_recorded(&local(), Some(&BothForward), &query("SILENT "));
        assert_eq!(
            row_strings(&result.expect("the nested shape answers when not denied")),
            vec![vec!["X".to_owned()]]
        );
        assert_eq!(
            kinds(&silenced),
            Vec::<(String, &str)>::new(),
            "{silenced:?}"
        );
    }

    #[test]
    fn non_silent_service_without_source_hard_fails() {
        // The engine's default EvalCtx has no remote source: a SERVICE must raise
        // EvalError::ServiceUnconfigured rather than silently contributing nothing.
        let engine = NativeSparqlEngine::new();
        let err = engine
            .query(
                &local(),
                SparqlRequest {
                    query: "SELECT ?o WHERE { ?s <http://example.org/knows> ?o \
                            SERVICE <http://example.org/ep> { ?o <http://example.org/name> ?n } }",
                    base_iri: None,
                    substitutions: &[],
                },
            )
            .unwrap_err();
        assert_eq!(err.code, EvalError::SERVICE_UNCONFIGURED_CODE);
        assert!(err.message.contains("SERVICE"), "got: {}", err.message);
    }

    #[test]
    fn silent_service_without_source_is_the_join_identity_and_is_recorded() {
        // No source at all: the invocation cannot succeed, so SILENT answers Ω0 — every
        // left row kept, unaugmented — and records the endpoint as unconfigured.
        let query = "SELECT ?o ?n WHERE { ?s <http://example.org/knows> ?o \
                     SERVICE SILENT <http://example.org/ep> { ?o <http://example.org/name> ?n } }";
        let (result, silenced) = run_recorded(&local(), None, query);
        assert_eq!(
            row_strings(&result.expect("SILENT answers Ω0")),
            vec![
                vec!["<http://example.org/x>".to_owned(), "UNBOUND".to_owned()],
                vec!["<http://example.org/y>".to_owned(), "UNBOUND".to_owned()],
            ]
        );
        assert_eq!(
            kinds(&silenced),
            [("http://example.org/ep".to_owned(), "unconfigured")]
        );
        // The neighbour: the same clause without SILENT is the unconfigured error.
        let (result, silenced) = run_recorded(&local(), None, &query.replace("SILENT ", ""));
        assert!(
            matches!(result, Err(EvalError::ServiceUnconfigured { .. })),
            "{result:?}"
        );
        assert_eq!(kinds(&silenced), Vec::<(String, &str)>::new());
        // And with a source that reaches the endpoint the same SILENT clause answers.
        let source =
            InProcessServiceResolver::new().with_endpoint("http://example.org/ep", endpoint());
        let (result, silenced) = run_recorded(&local(), Some(&source), query);
        assert_eq!(
            row_strings(&result.expect("answers")),
            vec![vec!["<http://example.org/x>".to_owned(), "X".to_owned()],]
        );
        assert_eq!(kinds(&silenced), Vec::<(String, &str)>::new());
    }

    #[test]
    fn a_catalog_denial_under_silent_is_the_join_identity_and_is_recorded() {
        use crate::service::{
            ServiceCapabilities, ServiceCapability, ServiceCatalog, ServiceProfile,
        };
        let denying = InProcessServiceResolver::new()
            .with_endpoint("http://example.org/ep", endpoint())
            .with_catalog(ServiceCatalog::default().with_service(
                "http://example.org/ep",
                ServiceProfile::new(ServiceCapabilities::granting([])),
            ));
        let query = "SELECT ?o ?n WHERE { ?s <http://example.org/knows> ?o \
                     SERVICE SILENT <http://example.org/ep> { ?o <http://example.org/name> ?n } }";
        let (result, silenced) = run_recorded(&local(), Some(&denying), query);
        assert_eq!(
            row_strings(&result.expect("SILENT answers Ω0")),
            vec![
                vec!["<http://example.org/x>".to_owned(), "UNBOUND".to_owned()],
                vec!["<http://example.org/y>".to_owned(), "UNBOUND".to_owned()],
            ]
        );
        assert_eq!(
            kinds(&silenced),
            [("http://example.org/ep".to_owned(), "denied")]
        );
        // Without SILENT: the structured denial.
        let (result, _) = run_recorded(&local(), Some(&denying), &query.replace("SILENT ", ""));
        assert!(
            matches!(result, Err(EvalError::ServiceDenied(_))),
            "{result:?}"
        );
        // A catalog that grants the service: the clause answers, nothing silenced.
        let granting = InProcessServiceResolver::new()
            .with_endpoint("http://example.org/ep", endpoint())
            .with_catalog(ServiceCatalog::default().with_service(
                "http://example.org/ep",
                ServiceProfile::new(ServiceCapabilities::granting([ServiceCapability::Query])),
            ));
        let (result, silenced) = run_recorded(&local(), Some(&granting), query);
        assert_eq!(
            row_strings(&result.expect("answers")),
            vec![vec!["<http://example.org/x>".to_owned(), "X".to_owned()]]
        );
        assert_eq!(kinds(&silenced), Vec::<(String, &str)>::new());
    }

    /// Fails each endpoint whose local name is a failure kind with that failure, and
    /// answers `?n = "ok"` for any other.
    struct FailingKinds;

    impl ServiceResolver for FailingKinds {
        fn resolve(&self, request: ServiceRequest<'_>) -> Result<ResolvedBindings, RemoteError> {
            let name = request
                .endpoint
                .strip_prefix("http://example.org/")
                .unwrap_or(request.endpoint);
            Err(match name {
                "transport" => RemoteError::Transport("connection refused".to_owned()),
                "decode" => RemoteError::Decode("not a results document".to_owned()),
                "source-read" => RemoteError::SourceRead("snapshot block unavailable".to_owned()),
                "unknown-stack-floor" => remote_error_for(EvalError::UnknownStackFloor {
                    construct: "query algebra",
                    cause: TEST_FLOOR_READ,
                }),
                "exchange-id-exhausted" => RemoteError::ExchangeIdExhausted,
                "disabled" => RemoteError::Disabled,
                "unconfigured" => RemoteError::Unconfigured("no handler".to_owned()),
                "denied" => RemoteError::Denied(ServiceDenial::new(
                    request.endpoint,
                    crate::service::ServiceCapability::Network,
                    "no network for it",
                )),
                "host-denied" => RemoteError::HostDenied {
                    endpoint: request.endpoint.to_owned(),
                    message: "rate limited".to_owned(),
                },
                _ => {
                    return Ok(ResolvedBindings {
                        variables: vec![Variable::new("n")],
                        rows: vec![vec![Some(TermValue::Literal {
                            lexical_form: "ok".to_owned(),
                            datatype: "http://www.w3.org/2001/XMLSchema#string".to_owned(),
                            language: None,
                            direction: None,
                        })]],
                        cell_limit_exceeded_at: None,
                    });
                }
            })
        }
    }

    const TEST_FLOOR_READ: purrdf_stack::FloorError = purrdf_stack::FloorError::Read {
        call: "pthread_getattr_np",
        code: 22,
    };

    #[test]
    fn unknown_stack_floor_survives_service_silent_and_remote_conversion() {
        for silent in ["", "SILENT "] {
            let query = format!(
                "SELECT ?n WHERE {{ SERVICE {silent}<http://example.org/unknown-stack-floor> {{ ?a ?b ?n }} }}"
            );
            let (result, silenced) = run_recorded(&local(), Some(&FailingKinds), &query);
            let error = result.expect_err("unknown native stack floor is fatal");
            assert_eq!(
                error,
                EvalError::UnknownStackFloor {
                    construct: "query algebra",
                    cause: TEST_FLOOR_READ,
                }
            );
            assert_eq!(
                std::error::Error::source(&error)
                    .and_then(|source| source.downcast_ref::<purrdf_stack::FloorError>()),
                Some(&TEST_FLOOR_READ)
            );
            assert!(silenced.is_empty());
        }
    }

    #[test]
    fn source_read_failure_survives_service_silent_and_remote_conversion() {
        let mapped = remote_error_for(EvalError::SourceRead(
            "snapshot block unavailable".to_owned(),
        ));
        assert!(matches!(mapped, RemoteError::SourceRead(_)));
        for silent in ["", "SILENT "] {
            let query = format!(
                "SELECT ?n WHERE {{ SERVICE {silent}<http://example.org/source-read> {{ ?a ?b ?n }} }}"
            );
            let (result, silenced) = run_recorded(&local(), Some(&FailingKinds), &query);
            assert!(
                matches!(result, Err(EvalError::SourceRead(message)) if message == "snapshot block unavailable")
            );
            assert_eq!(silenced.len(), 0);
        }
    }

    #[test]
    fn exchange_id_exhaustion_survives_service_silent_and_remote_conversion() {
        assert!(matches!(
            remote_error_for(EvalError::ExchangeIdExhausted),
            RemoteError::ExchangeIdExhausted
        ));
        for silent in ["", "SILENT "] {
            let query = format!(
                "SELECT ?n WHERE {{ SERVICE {silent}<http://example.org/exchange-id-exhausted> {{ ?a ?b ?n }} }}"
            );
            let (result, silenced) = run_recorded(&local(), Some(&FailingKinds), &query);
            let error = result.expect_err("identifier exhaustion is fatal");
            assert!(matches!(error, EvalError::ExchangeIdExhausted));
            assert_eq!(
                error.diagnostic_code(),
                Some("native-sparql-exchange-id-exhausted")
            );
            assert_eq!(silenced.len(), 0);
        }
    }

    #[test]
    fn every_failed_invocation_kind_is_silenced_and_recorded() {
        const KINDS: [&str; 6] = [
            "transport",
            "decode",
            "disabled",
            "unconfigured",
            "denied",
            "host-denied",
        ];
        let arm = |name: &str, silent: &str| {
            format!("{{ SERVICE {silent}<http://example.org/{name}> {{ ?a ?b ?n }} }}")
        };
        let mut arms: Vec<String> = KINDS.iter().map(|name| arm(name, "SILENT ")).collect();
        arms.push("{ VALUES ?e { \"lit\" } SERVICE SILENT ?e { ?a ?b ?n } }".to_owned());
        arms.push(arm("answers", "SILENT "));
        let query = format!("SELECT ?n WHERE {{ {} }}", arms.join(" UNION "));
        let (result, silenced) = run_recorded(&local(), Some(&FailingKinds), &query);
        // Seven Ω0 rows and the one answer.
        let mut expected = vec![vec!["UNBOUND".to_owned()]; 7];
        expected.push(vec!["ok".to_owned()]);
        assert_eq!(
            row_strings(&result.expect("every failure is silenced")),
            expected
        );
        let mut expected: Vec<(String, &str)> = KINDS
            .iter()
            .map(|name| (format!("http://example.org/{name}"), *name))
            .collect();
        expected.push(("\"lit\"".to_owned(), "not-an-iri"));
        expected.sort();
        assert_eq!(
            kinds(&silenced),
            expected,
            "one record per failure, in order"
        );
        assert!(
            silenced.iter().all(|record| !record.message.is_empty()),
            "{silenced:?}"
        );

        // Without SILENT each is its own error, and nothing is recorded.
        for name in KINDS {
            let query = format!("SELECT ?n WHERE {} ", arm(name, ""));
            let (result, silenced) = run_recorded(&local(), Some(&FailingKinds), &query);
            let error = result.expect_err(name);
            match name {
                "unconfigured" => {
                    let EvalError::ServiceUnconfigured { endpoint, cause } = &error else {
                        panic!("{error:?}");
                    };
                    assert_eq!(endpoint, "http://example.org/unconfigured");
                    assert!(matches!(cause, RemoteError::Unconfigured(_)), "{cause:?}");
                    // The text a caller read before the payload was typed.
                    assert_eq!(
                        error.to_string(),
                        "SERVICE federation error: SERVICE <http://example.org/unconfigured>: no handler"
                    );
                    assert!(
                        std::error::Error::source(&error).is_some_and(|source| source
                            .downcast_ref::<RemoteError>()
                            == Some(cause))
                    );
                }
                "denied" => assert!(matches!(error, EvalError::ServiceDenied(_)), "{error:?}"),
                "host-denied" => {
                    assert!(
                        matches!(error, EvalError::ServiceHostDenied { .. }),
                        "{error:?}"
                    );
                }
                _ => {
                    let EvalError::Remote { endpoint, cause } = &error else {
                        panic!("{error:?}");
                    };
                    assert_eq!(endpoint, &format!("http://example.org/{name}"));
                    let text = match name {
                        "transport" => "transport: connection refused",
                        "decode" => "decode: not a results document",
                        _ => "federation disabled",
                    };
                    assert_eq!(
                        error.to_string(),
                        format!("SERVICE federation error: SERVICE <{endpoint}>: {text}")
                    );
                    assert!(
                        std::error::Error::source(&error).is_some_and(|source| source
                            .downcast_ref::<RemoteError>()
                            == Some(cause))
                    );
                    let expected = match name {
                        "transport" => matches!(cause, RemoteError::Transport(_)),
                        "decode" => matches!(cause, RemoteError::Decode(_)),
                        _ => matches!(cause, RemoteError::Disabled),
                    };
                    assert!(expected, "{name}: {cause:?}");
                }
            }
            assert_eq!(
                kinds(&silenced),
                Vec::<(String, &str)>::new(),
                "{name}: {silenced:?}"
            );
        }
        let (result, _) = run_recorded(
            &local(),
            Some(&FailingKinds),
            "SELECT ?n WHERE { VALUES ?e { \"lit\" } SERVICE ?e { ?a ?b ?n } }",
        );
        assert!(
            matches!(result, Err(EvalError::Unsupported { .. })),
            "{result:?}"
        );
    }

    // ── custom-aggregate / custom-function SERVICE forwarding refusals ────────

    #[test]
    fn custom_aggregate_inside_a_service_body_is_refused_at_the_forwarding_boundary() {
        let source = InProcessServiceResolver::new();
        let err = run_with_source(
            &local(),
            &source,
            "SELECT ?s WHERE { SERVICE <http://example.org/ep> { \
             SELECT ?s (AGG(<http://example.org/customAgg>, ?n) AS ?v) WHERE { ?s <http://example.org/name> ?n } \
             GROUP BY ?s } }",
        )
        .unwrap_err();
        assert!(matches!(err, EvalError::Unsupported { .. }), "got {err:?}");
        assert!(
            err.to_string()
                .contains("custom-aggregate call inside a SERVICE body"),
            "got {err}"
        );
    }

    #[test]
    fn custom_aggregate_inside_a_silent_service_body_is_refused_too() {
        let source = InProcessServiceResolver::new();
        let err = run_with_source(
            &local(),
            &source,
            "SELECT ?s WHERE { SERVICE SILENT <http://example.org/ep> { \
             SELECT ?s (AGG(<http://example.org/customAgg>, ?n) AS ?v) WHERE { ?s <http://example.org/name> ?n } \
             GROUP BY ?s } }",
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("custom-aggregate call inside a SERVICE body"),
            "SILENT promises an empty result from a failed endpoint, never a wrong one from a \
             misread AGG(<iri>, …) call: {err}"
        );
    }

    // ── LATERAL / SERVICE forwarding guard ─────────────────────────────────────

    #[test]
    fn silent_service_forwards_lateral_text_and_silences_a_rejection() {
        // A written LATERAL inside a SERVICE SILENT body is forwarded like any other
        // construct — including one nested inside a variable-endpoint SERVICE — and an
        // endpoint that rejects it is an invocation that failed: Ω0 under SILENT, and an
        // error without it.
        let bodies = [
            "?s <http://example.org/name> ?n LATERAL { ?n <http://example.org/knows> ?x }",
            "?a <http://example.org/hasEndpoint> ?g SERVICE ?g { ?c <http://example.org/q> ?n \
             LATERAL { ?e <http://example.org/f> ?f } }",
        ];
        for body in bodies {
            let answering =
                HttpRemoteQuerySource::new(answer_with(|request: HttpExchangeRequest<'_>| {
                    assert!(
                        query_text(&request).contains("LATERAL {"),
                        "the LATERAL clause must reach the endpoint verbatim: {}",
                        query_text(&request)
                    );
                    Ok(br#"{"head":{"vars":["n"]},"results":{"bindings":[
                    {"n":{"type":"literal","value":"X"}}
                ]}}"#
                        .to_vec())
                }));
            let rejecting =
                HttpRemoteQuerySource::new(answer_with(|_request: HttpExchangeRequest<'_>| {
                    Err(HttpFailure::Transport(
                        "400: LATERAL is not supported".to_owned(),
                    ))
                }));
            let silent = format!(
                "SELECT ?n WHERE {{ SERVICE SILENT <http://example.org/ep> {{ {body} }} }}"
            );
            let (result, silenced) = run_recorded(&local(), Some(&answering), &silent);
            assert_eq!(
                row_strings(&result.expect("forwarded and answered")),
                vec![vec!["X".to_owned()]],
                "{body}"
            );
            assert_eq!(kinds(&silenced), Vec::<(String, &str)>::new());
            let (result, silenced) = run_recorded(&local(), Some(&rejecting), &silent);
            assert_eq!(
                row_strings(&result.expect("a rejection is silenced")),
                vec![vec!["UNBOUND".to_owned()]],
                "{body}"
            );
            assert_eq!(
                kinds(&silenced),
                [("http://example.org/ep".to_owned(), "transport")]
            );
            let (result, _) =
                run_recorded(&local(), Some(&rejecting), &silent.replace("SILENT ", ""));
            assert!(
                matches!(result, Err(EvalError::Remote { .. })),
                "{body}: {result:?}"
            );
        }
    }

    #[test]
    fn nonsilent_service_forwards_lateral_text() {
        // The regression this pins: a non-silent SERVICE body containing a WRITTEN
        // LATERAL clause must forward the body — LATERAL text included — to the
        // endpoint, because the hazard the SILENT-scoped refusal guards against (a
        // SILENT clause swallowing the endpoint's rejection into the join
        // identity) does not exist here: the endpoint's verdict, whatever it is,
        // surfaces honestly. This also demonstrates that
        // `purrdf_sparql_algebra::serialize`'s `LATERAL` emission arm is live
        // production code, not a producer with no consumer: LATERAL is Apache
        // Jena's own extension, and a Jena-backed (or otherwise LATERAL-capable)
        // endpoint answers it.
        let posts = AtomicUsize::new(0);
        let source = HttpRemoteQuerySource::new(answer_with(|request: HttpExchangeRequest<'_>| {
            posts.fetch_add(1, Ordering::Relaxed);
            assert!(
                query_text(&request).contains("LATERAL {"),
                "the LATERAL clause must reach the endpoint verbatim: {}",
                query_text(&request)
            );
            Ok(br#"{"head":{"vars":["n"]},"results":{"bindings":[
                {"n":{"type":"literal","value":"X"}}
            ]}}"#
                .to_vec())
        }));
        let result = run_with_source(
            &local(),
            &source,
            "SELECT ?n WHERE { SERVICE <http://example.org/ep> { \
             ?s <http://example.org/name> ?n LATERAL { ?n <http://example.org/knows> ?x } } }",
        )
        .expect("a non-silent SERVICE body must forward a written LATERAL clause");
        assert_eq!(
            posts.load(Ordering::Relaxed),
            1,
            "the request must actually be issued, not refused locally"
        );
        assert_eq!(row_strings(&result), vec![vec!["X".to_owned()]]);
    }

    #[test]
    fn custom_function_inside_a_non_silent_service_body_forwards_and_answers() {
        // The regression this pins: `Function::Custom` is exactly how the SPARQL grammar
        // expects a remote endpoint's OWN extension functions to be written (the parser
        // falls through to `Function::Custom` for any call-position IRI outside a
        // configured namespace), so a non-silent SERVICE body containing one must still be
        // forwarded — an endpoint that does not recognize it fails loudly on its own
        // account, and that failure already surfaces as an honest `EvalError::Remote`
        // rather than a silent wrong answer.
        let posts = AtomicUsize::new(0);
        let source = HttpRemoteQuerySource::new(answer_with(|request: HttpExchangeRequest<'_>| {
            posts.fetch_add(1, Ordering::Relaxed);
            assert!(
                query_text(&request).contains("http://example.org/customFn"),
                "the custom function call must reach the endpoint verbatim: {}",
                query_text(&request)
            );
            Ok(br#"{"head":{"vars":["n"]},"results":{"bindings":[
                {"n":{"type":"literal","value":"X"}}
            ]}}"#
                .to_vec())
        }));
        let result = run_with_source(
            &local(),
            &source,
            "SELECT ?n WHERE { SERVICE <http://example.org/ep> { \
             ?s <http://example.org/name> ?n . FILTER(<http://example.org/customFn>(?n) > 0) } }",
        )
        .expect("a non-silent SERVICE body must forward a custom scalar-function call");
        assert_eq!(
            posts.load(Ordering::Relaxed),
            1,
            "the request must actually be issued, not refused locally"
        );
        assert_eq!(row_strings(&result), vec![vec!["X".to_owned()]]);
    }

    #[test]
    fn custom_function_inside_a_silent_service_body_forwards_and_silences_a_rejection() {
        // A custom scalar function is how a remote endpoint's own extension functions are
        // written, so a SERVICE SILENT body carrying one — at the top of a FILTER or
        // nested inside another call's arguments — is forwarded; an endpoint that does not
        // know it fails the invocation, which SILENT answers with Ω0.
        for filter in [
            "FILTER(<http://example.org/customFn>(?n) > 0)",
            "FILTER(CONCAT(<http://example.org/customFn>(?n), \"a\") = \"Xa\")",
        ] {
            let answering =
                HttpRemoteQuerySource::new(answer_with(|request: HttpExchangeRequest<'_>| {
                    assert!(
                        query_text(&request).contains("http://example.org/customFn"),
                        "{}",
                        query_text(&request)
                    );
                    Ok(br#"{"head":{"vars":["n"]},"results":{"bindings":[
                    {"n":{"type":"literal","value":"X"}}
                ]}}"#
                        .to_vec())
                }));
            let rejecting =
                HttpRemoteQuerySource::new(answer_with(|_request: HttpExchangeRequest<'_>| {
                    Err(HttpFailure::Transport("400: unknown function".to_owned()))
                }));
            let silent = format!(
                "SELECT ?n WHERE {{ SERVICE SILENT <http://example.org/ep> {{ \
                 ?s <http://example.org/name> ?n . {filter} }} }}"
            );
            let (result, silenced) = run_recorded(&local(), Some(&answering), &silent);
            assert_eq!(
                row_strings(&result.expect("forwarded and answered")),
                vec![vec!["X".to_owned()]]
            );
            assert_eq!(kinds(&silenced), Vec::<(String, &str)>::new());
            let (result, silenced) = run_recorded(&local(), Some(&rejecting), &silent);
            assert_eq!(
                row_strings(&result.expect("a rejection is silenced")),
                vec![vec!["UNBOUND".to_owned()]]
            );
            assert_eq!(
                kinds(&silenced),
                [("http://example.org/ep".to_owned(), "transport")]
            );
            let (result, _) =
                run_recorded(&local(), Some(&rejecting), &silent.replace("SILENT ", ""));
            assert!(
                matches!(result, Err(EvalError::Remote { .. })),
                "{result:?}"
            );
        }
    }

    #[test]
    fn custom_aggregate_refusal_precedes_the_no_source_check() {
        // No remote source configured at all: the forwarding refusal must still win —
        // it is checked before the endpoint/source resolution, exactly like the
        // property-function refusal it mirrors.
        let engine = NativeSparqlEngine::new();
        let err = engine
            .query(
                &local(),
                SparqlRequest {
                    query: "SELECT ?s WHERE { SERVICE <http://example.org/ep> { \
                            SELECT ?s (AGG(<http://example.org/customAgg>, ?n) AS ?v) WHERE { \
                            ?s <http://example.org/name> ?n } GROUP BY ?s } }",
                    base_iri: None,
                    substitutions: &[],
                },
            )
            .unwrap_err();
        assert!(
            err.message
                .contains("custom-aggregate call inside a SERVICE body"),
            "got: {}",
            err.message
        );
    }

    #[test]
    fn non_silent_unknown_endpoint_with_source_hard_fails() {
        let source = InProcessServiceResolver::new(); // endpoint not registered
        let err = run_with_source(
            &local(),
            &source,
            "SELECT ?o WHERE { ?s <http://example.org/knows> ?o \
             SERVICE <http://example.org/missing> { ?o <http://example.org/name> ?n } }",
        )
        .unwrap_err();
        assert!(matches!(err, EvalError::Remote { .. }), "got {err:?}");
    }

    // ── LATERAL variable-endpoint SERVICE forwarding counts ───────────────────

    /// `:row{i} :endpoint <http://example.org/ep{i}>` for `i` in `0..n`.
    fn multi_endpoint_local(n: usize) -> Arc<RdfDataset> {
        let mut b = RdfDatasetBuilder::new();
        let endpoint = b.intern_iri("http://example.org/endpoint").unwrap();
        for i in 0..n {
            let row = b.intern_iri(&format!("http://example.org/row{i}")).unwrap();
            let ep = b.intern_iri(&format!("http://example.org/ep{i}")).unwrap();
            b.push_quad(row, endpoint, ep, None).unwrap();
        }
        b.freeze().expect("freeze")
    }

    /// Endpoint `i` contains `:s :name "ep{i}"`.
    fn multi_endpoint(i: usize) -> Arc<RdfDataset> {
        let mut b = RdfDatasetBuilder::new();
        let name = b.intern_iri("http://example.org/name").unwrap();
        let s = b.intern_iri("http://example.org/s").unwrap();
        let lit = b
            .intern_literal(RdfLiteral::simple(format!("ep{i}")))
            .unwrap();
        b.push_quad(s, name, lit, None).unwrap();
        b.freeze().expect("freeze")
    }

    /// Register `n` distinct in-memory endpoints.
    fn multi_source(n: usize) -> InProcessServiceResolver {
        let mut src = InProcessServiceResolver::new();
        for i in 0..n {
            src = src.with_endpoint(format!("http://example.org/ep{i}"), multi_endpoint(i));
        }
        src
    }

    /// A `ServiceResolver` wrapper that counts `query()` calls.
    struct CountingSource<'a> {
        inner: &'a (dyn ServiceResolver + Sync),
        count: AtomicUsize,
    }

    impl<'a> CountingSource<'a> {
        fn new(inner: &'a (dyn ServiceResolver + Sync)) -> Self {
            Self {
                inner,
                count: AtomicUsize::new(0),
            }
        }
        fn count(&self) -> usize {
            self.count.load(Ordering::Relaxed)
        }
    }

    impl ServiceResolver for CountingSource<'_> {
        fn resolve(&self, request: ServiceRequest<'_>) -> Result<ResolvedBindings, RemoteError> {
            self.count.fetch_add(1, Ordering::Relaxed);
            self.inner.resolve(request)
        }
    }

    #[test]
    fn variable_service_forwards_once_per_distinct_endpoint_binding() {
        // Four left rows, each binding `?g` to a distinct endpoint → the LATERAL
        // path must forward once for every distinct endpoint (four forwards).
        let n = 4;
        let ds = multi_endpoint_local(n);
        let source = multi_source(n);
        let counting = CountingSource::new(&source);
        let result = run_with_source(
            &ds,
            &counting,
            "SELECT * WHERE { ?x <http://example.org/endpoint> ?g \
             SERVICE ?g { ?s <http://example.org/name> ?name } }",
        )
        .expect("query");
        assert_eq!(
            counting.count(),
            n,
            "variable SERVICE should forward once per distinct endpoint"
        );
        assert_eq!(row_strings(&result).len(), n);
    }

    // ── Federation under governors ────────────────────────────────────────────

    /// The namespace every governed-federation fixture uses.
    const EX: &str = "http://example.org/";

    /// A source that answers any endpoint with `rows` fixed single-column rows, counting
    /// every call it receives.
    ///
    /// Fixed rows rather than a forwarded evaluation, so a test can state the response
    /// size — and therefore the exact charge — directly. The call counter is incremented
    /// **before** the signal is polled, so a test asserting zero calls is really asserting
    /// that the request was never issued, not that the source declined it.
    #[derive(Debug)]
    struct FixtureSource {
        /// How many rows every response carries.
        rows: usize,
        /// How many times `query` has been called.
        calls: AtomicUsize,
    }

    impl FixtureSource {
        /// A source answering with `rows` rows.
        fn new(rows: usize) -> Self {
            Self {
                rows,
                calls: AtomicUsize::new(0),
            }
        }

        /// How many requests this source has been given.
        fn calls(&self) -> usize {
            self.calls.load(Ordering::Relaxed)
        }
    }

    impl ServiceResolver for FixtureSource {
        fn resolve(&self, request: ServiceRequest<'_>) -> Result<ResolvedBindings, RemoteError> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            if let Some(trip) = request.stop_trip() {
                return Err(trip);
            }
            let admitted = request
                .max_intermediate_cells
                .and_then(|cells| usize::try_from(cells).ok())
                .unwrap_or(self.rows)
                .min(self.rows);
            Ok(ResolvedBindings {
                variables: vec![Variable::new("n")],
                rows: (0..admitted)
                    .map(|i| vec![Some(TermValue::Iri(format!("{EX}r{i}")))])
                    .collect(),
                cell_limit_exceeded_at: (self.rows > admitted)
                    .then(|| (admitted as u64).saturating_add(1)),
            })
        }
    }

    /// A source that reports a governor of the **executing engine** rather than an
    /// endpoint failure — what a real source returns when the stop signal it was handed
    /// fires mid-exchange.
    #[derive(Debug)]
    struct StoppedSource(StopCause);

    impl ServiceResolver for StoppedSource {
        fn resolve(&self, _request: ServiceRequest<'_>) -> Result<ResolvedBindings, RemoteError> {
            Err(RemoteError::Governed(TrippedGovernor::Stopped {
                cause: self.0,
            }))
        }
    }

    /// `SERVICE [SILENT] <http://example.org/sparql> { ?s ?p ?o }`.
    fn service_pattern(silent: bool) -> GraphPattern {
        GraphPattern::Service {
            name: NamedNodePattern::NamedNode(NamedNode::new_unchecked(format!("{EX}sparql"))),
            inner: Child::new(GraphPattern::Bgp {
                patterns: vec![TriplePattern {
                    subject: TermPattern::Variable(Variable::new("s")),
                    predicate: NamedNodePattern::Variable(Variable::new("p")),
                    object: TermPattern::Variable(Variable::new("o")),
                }],
            }),
            silent,
        }
    }

    /// The same query with the `SERVICE` clause gone and its `rows` rows supplied inline:
    /// one node entry and the same committed rows over the same one-column schema, and
    /// nothing else. Every charge the two patterns share therefore cancels, which is what
    /// makes the difference between them exactly the federation's own charges.
    fn inline_pattern(rows: usize) -> GraphPattern {
        GraphPattern::Values {
            variables: vec![Variable::new("n")],
            bindings: (0..rows)
                .map(|i| {
                    vec![Some(GroundTerm::NamedNode(NamedNode::new_unchecked(
                        format!("{EX}r{i}"),
                    )))]
                })
                .collect(),
        }
    }

    /// An empty dataset: every fixture here answers from the remote source, so the local
    /// side contributes no rows and no charges of its own.
    fn empty_dataset() -> Arc<RdfDataset> {
        RdfDatasetBuilder::new()
            .freeze()
            .expect("an empty dataset is positionally valid")
    }

    /// What one governed federated evaluation observed.
    #[derive(Debug)]
    struct GovernedRun {
        /// Whether the result came back truncated rather than complete.
        truncated: bool,
        /// The rows it kept.
        rows: usize,
        /// The columns those rows carry.
        columns: usize,
        /// The governor that stopped it, if one did.
        tripped: Option<TrippedGovernor>,
        /// Fuel charged.
        fuel: u64,
        /// The invocations `SILENT` absorbed.
        silenced: purrdf_core::SilencedEvidence,
    }

    /// Evaluate `pattern` over an empty dataset under `governors`, with `source` injected.
    fn run_governed(
        pattern: &GraphPattern,
        source: &(dyn ServiceResolver + Sync),
        governors: &QueryGovernors,
    ) -> GovernedRun {
        let dataset = empty_dataset();
        let state = Arc::new(GovernorState::new(governors));
        let mut ctx = EvalCtx::new(&*dataset)
            .with_remote(source)
            .with_governors(Arc::clone(&state));
        let evaluated =
            crate::eval::eval_evaluated(pattern, &mut ctx).expect("evaluation must not fail");
        let evidence = state.evidence();
        GovernedRun {
            truncated: evaluated.is_truncated(),
            rows: evaluated.rows().len(),
            columns: evaluated.rows().schema.len(),
            tripped: evidence.tripped(),
            fuel: evidence.consumed_in(ResourceDimension::Fuel),
            silenced: evidence.silenced,
        }
    }

    #[test]
    fn service_silent_cannot_swallow_a_budget_trip() {
        // A remote-request ceiling of zero trips at the request charge, before dispatch —
        // and does so under SILENT.
        let source = FixtureSource::new(3);
        let run = run_governed(
            &service_pattern(true),
            &source,
            &QueryGovernors::UNBOUNDED.with_max_remote_requests(0),
        );

        assert_eq!(source.calls(), 0, "the refused request must not be issued");
        assert!(
            run.truncated,
            "SILENT is a statement about the endpoint, never about this engine's budget"
        );
        assert_eq!(
            run.tripped,
            Some(TrippedGovernor::Budget {
                dimension: ResourceDimension::RemoteRequests,
                limit: 0,
                consumed: 1,
            })
        );
        assert_eq!(
            run.rows, 0,
            "the empty bag, never the join identity: an identity row makes the surrounding \
             join a no-op, so the final result would look complete and be wrong"
        );
        assert_eq!(
            run.columns, 3,
            "an immediate trip still carries the SERVICE pattern's declared schema"
        );
        assert!(
            run.silenced.is_empty(),
            "a trip is not a silenced invocation"
        );

        // The identical SILENT clause with the ceiling lifted really does complete, so the
        // assertions above are about the governor and not about the query.
        let unbounded = run_governed(
            &service_pattern(true),
            &FixtureSource::new(3),
            &QueryGovernors::UNBOUNDED,
        );
        assert!(!unbounded.truncated);
        assert_eq!(unbounded.rows, 3);
    }

    #[test]
    fn a_governor_the_source_reports_is_not_silenceable_either() {
        // A source handed the stop signal can observe it firing DURING the exchange, when
        // nothing else can. What it reports back is a governor, not an endpoint failure,
        // so SILENT does not swallow it — and the evidence names the same governor the
        // result does.
        let run = run_governed(
            &service_pattern(true),
            &StoppedSource(StopCause::Cancelled),
            &QueryGovernors::UNBOUNDED,
        );
        assert!(run.truncated);
        assert_eq!(
            run.tripped,
            Some(TrippedGovernor::Stopped {
                cause: StopCause::Cancelled
            })
        );
        assert_eq!(run.rows, 0);
        assert_eq!(
            run.columns, 3,
            "a source-reported trip still carries the SERVICE pattern's declared schema"
        );
    }

    #[test]
    fn an_expired_deadline_prevents_the_remote_request_from_being_issued() {
        let source = FixtureSource::new(3);
        let deadline: Arc<dyn StopSignal> = Arc::new(WallDeadline::after(Duration::ZERO));
        let run = run_governed(
            &service_pattern(false),
            &source,
            &QueryGovernors::UNBOUNDED.with_stop_signal(Arc::clone(&deadline)),
        );

        assert_eq!(
            source.calls(),
            0,
            "zero invocations is the only assertion that pins ordering: an implementation \
             that polled AFTER the network call returned would also report a trip"
        );
        assert!(run.truncated);
        assert_eq!(
            run.tripped,
            Some(TrippedGovernor::Stopped {
                cause: StopCause::Deadline
            })
        );
        assert_eq!(run.rows, 0);
        assert_eq!(
            run.columns, 3,
            "a pre-dispatch stop still carries the SERVICE pattern's declared schema"
        );

        // …and the seam refuses on its own account, not merely the evaluator around it: a
        // source handed an already-latched signal never reaches its transport.
        let posts = AtomicUsize::new(0);
        let source = HttpRemoteQuerySource::new(answer_with(|request: HttpExchangeRequest<'_>| {
            assert!(
                request.stop.is_some(),
                "the signal must travel with the call"
            );
            posts.fetch_add(1, Ordering::Relaxed);
            Ok(Vec::new())
        }));
        let err = source
            .resolve(
                ServiceRequest::new(&format!("{EX}sparql"), "SELECT * WHERE { ?s ?p ?o }")
                    .with_stop(Some(&deadline)),
            )
            .expect_err("an expired deadline refuses the request");
        assert_eq!(
            err,
            RemoteError::Governed(TrippedGovernor::Stopped {
                cause: StopCause::Deadline
            })
        );
        assert_eq!(
            posts.load(Ordering::Relaxed),
            0,
            "the transport must never be reached"
        );
    }

    #[test]
    fn remote_requests_and_ingested_rows_are_charged() {
        const N: usize = 5;

        // METERED, not UNBOUNDED: an ungoverned execution charges nothing by design, so
        // UNBOUNDED would report zero for both runs and the comparison would be vacuous.
        let source = FixtureSource::new(N);
        let federated = run_governed(&service_pattern(false), &source, &QueryGovernors::METERED);
        assert_eq!(federated.tripped, None, "the metering run must complete");
        assert_eq!(federated.rows, N);
        assert_eq!(source.calls(), 1);

        let inline = run_governed(
            &inline_pattern(N),
            &FixtureSource::new(0),
            &QueryGovernors::METERED,
        );
        assert_eq!(inline.tripped, None);
        assert_eq!(inline.rows, N);

        // Schedule v1: one `remote-request-issued`, then one `remote-row-ingested` per row
        // of the response. Everything else the two runs do is identical and cancels.
        assert_eq!(
            federated.fuel,
            inline.fuel + 1 + N as u64,
            "the federation costs exactly one request plus one unit per ingested row"
        );

        // A cell ceiling below the response's size trips the cardinality governor. The
        // source materializes only the admitted prefix and reports the first refused row;
        // ingest interns that prefix but never allocates the overflowing row.
        let source = FixtureSource::new(N);
        let cells = N as u64 - 1; // one column, so cells == rows
        let capped = run_governed(
            &service_pattern(false),
            &source,
            &QueryGovernors::METERED.with_max_intermediate_cells(cells),
        );
        assert!(capped.truncated);
        assert_eq!(
            capped.tripped,
            Some(TrippedGovernor::Budget {
                dimension: ResourceDimension::IntermediateCells,
                limit: cells,
                consumed: N as u64,
            }),
            "a remote bag is an intermediate bag: arriving from outside the dataset is not \
             a way past the memory ceiling"
        );
        assert_eq!(
            capped.rows,
            N - 1,
            "the admitted prefix is useful, and the limit+1 row is never materialized"
        );
    }

    /// A `ServiceResolver` wrapper that records the ceiling each request it was handed
    /// carried, then delegates. What a test asserts against, never a raw governor limit:
    /// a resolver only ever sees a [`ServiceRequest`], so that is what must be checked.
    struct RecordingSource<'a> {
        inner: &'a (dyn ServiceResolver + Sync),
        seen: Mutex<Vec<Option<u64>>>,
    }

    impl<'a> RecordingSource<'a> {
        fn new(inner: &'a (dyn ServiceResolver + Sync)) -> Self {
            Self {
                inner,
                seen: Mutex::new(Vec::new()),
            }
        }

        fn seen(&self) -> Vec<Option<u64>> {
            self.seen.lock().expect("uncontended").clone()
        }
    }

    impl ServiceResolver for RecordingSource<'_> {
        fn resolve(&self, request: ServiceRequest<'_>) -> Result<ResolvedBindings, RemoteError> {
            self.seen
                .lock()
                .expect("uncontended")
                .push(request.max_intermediate_cells);
            self.inner.resolve(request)
        }
    }

    #[test]
    fn resolver_never_sees_the_metering_sentinel_as_a_caller_ceiling() {
        // Neighbour case one — the one this test exists to catch: `METERED` alone is
        // exactly what an ungoverned `queryAsync` and a `queryGovernedAsync` that sets
        // only a deadline both run under (see `GovernorArgs::ceilings` in `purrdf-wasm`).
        // It engages the intermediate-cell dimension for bookkeeping, but no caller
        // configured a ceiling, so the resolver must see `None` — never `METERED`'s
        // `u64::MAX - 1` sentinel handed over as if it were a real bound.
        let fixture = FixtureSource::new(3);
        let recording = RecordingSource::new(&fixture);
        let run = run_governed(
            &service_pattern(false),
            &recording,
            &QueryGovernors::METERED,
        );
        assert_eq!(run.tripped, None, "the metering run must complete");
        assert_eq!(run.rows, 3);
        assert_eq!(
            recording.seen(),
            vec![None],
            "an unconfigured cell ceiling must never reach a resolver as a value"
        );

        // Neighbour case two: a caller who DID narrow the ceiling must still see the
        // exact number they set. Proving case one drops the sentinel is worthless if the
        // fix also drops every real ceiling — this is the control that shows it did not.
        let fixture = FixtureSource::new(3);
        let recording = RecordingSource::new(&fixture);
        let run = run_governed(
            &service_pattern(false),
            &recording,
            &QueryGovernors::METERED.with_max_intermediate_cells(5000),
        );
        assert_eq!(run.tripped, None);
        assert_eq!(
            recording.seen(),
            vec![Some(5000)],
            "a caller-configured ceiling must reach the resolver exactly"
        );
    }

    #[test]
    fn a_fuel_trip_inside_service_silent_stays_a_trip() {
        // Metered, the clause costs `fuel` in all; one unit less trips inside it, after
        // the request went out. SILENT does not turn that into Ω0: the result is a
        // truncation naming the fuel governor, and nothing is recorded as silenced.
        let complete = run_governed(
            &service_pattern(true),
            &FixtureSource::new(3),
            &QueryGovernors::METERED,
        );
        assert!(!complete.truncated);
        assert_eq!(complete.rows, 3);
        let source = FixtureSource::new(3);
        let run = run_governed(
            &service_pattern(true),
            &source,
            &QueryGovernors::METERED.with_fuel(complete.fuel - 1),
        );
        assert_eq!(source.calls(), 1, "the trip comes after the request");
        assert!(run.truncated);
        assert!(
            matches!(
                run.tripped,
                Some(TrippedGovernor::Budget {
                    dimension: ResourceDimension::Fuel,
                    ..
                })
            ),
            "{:?}",
            run.tripped
        );
        assert_ne!(
            (run.rows, run.columns),
            (1, 0),
            "never the join identity a silenced invocation answers"
        );
        assert_eq!(kinds(&run.silenced), Vec::<(String, &str)>::new());
    }

    #[test]
    fn a_transport_error_under_silent_still_yields_the_join_identity() {
        // The regression guard: `SILENT` is about the endpoint, and an unreachable
        // endpoint IS the endpoint. Governed or not, the behaviour is exactly what it was
        // before governors existed — one empty row, so the surrounding join is a no-op.
        let source = InProcessServiceResolver::new(); // nothing registered
        for governors in [QueryGovernors::UNBOUNDED, QueryGovernors::METERED] {
            let run = run_governed(&service_pattern(true), &source, &governors);
            assert!(
                !run.truncated,
                "a transport error under SILENT is a swallowed failure, not a truncation"
            );
            assert_eq!(run.tripped, None);
            assert_eq!(run.rows, 1, "the join identity is one row");
            assert_eq!(run.columns, 0, "…and it binds nothing");
            assert_eq!(kinds(&run.silenced), [(format!("{EX}sparql"), "transport")]);
        }
    }

    #[test]
    fn fixed_service_forwards_exactly_once_regardless_of_left_rows() {
        // Four left rows, but the endpoint is fixed → one forward total.
        let n = 4;
        let ds = multi_endpoint_local(n);
        let source = multi_source(n);
        let counting = CountingSource::new(&source);
        let result = run_with_source(
            &ds,
            &counting,
            "SELECT * WHERE { ?x <http://example.org/endpoint> ?g \
             SERVICE <http://example.org/ep0> { ?s <http://example.org/name> ?name } }",
        )
        .expect("query");
        assert_eq!(
            counting.count(),
            1,
            "fixed SERVICE should forward exactly once"
        );
        assert_eq!(row_strings(&result).len(), n);
    }

    // ── Forwarded-body sanitizer: blank-node VALUES pushdown stripping ────────────

    /// `:s <http://example.org/hasAnon> _:bn` — an outer row whose bound variable is a blank
    /// node, the shape that drives correlated substitution's injected `Values`
    /// pushdown into a forwarded `SERVICE` body.
    fn local_with_blank() -> Arc<RdfDataset> {
        let mut b = RdfDatasetBuilder::new();
        let has_anon = b.intern_iri("http://example.org/hasAnon").unwrap();
        let s = b.intern_iri("http://example.org/s").unwrap();
        let bn = b.intern_blank("bn", BlankScope::DEFAULT).unwrap();
        b.push_quad(s, has_anon, bn, None).unwrap();
        b.freeze().expect("freeze")
    }

    /// `:s <http://example.org/hasTarget> <http://example.org/t>` — the same LATERAL/SERVICE shape as
    /// [`local_with_blank`], but the outer-bound variable is an IRI: the pushdown
    /// restriction over it IS legal `VALUES` syntax and must survive forwarding.
    fn local_with_iri() -> Arc<RdfDataset> {
        let mut b = RdfDatasetBuilder::new();
        let has_target = b.intern_iri("http://example.org/hasTarget").unwrap();
        let s = b.intern_iri("http://example.org/s").unwrap();
        let t = b.intern_iri("http://example.org/t").unwrap();
        b.push_quad(s, has_target, t, None).unwrap();
        b.freeze().expect("freeze")
    }

    #[test]
    fn forwarded_service_text_never_carries_a_blank_node_values_cell() {
        // The regression this pins: correlated substitution
        // injects `Join(leaf, Values { bn -> _:blank })` into a LATERAL SERVICE body
        // when the outer row binds a blank node. Forwarding that unsanitized would
        // serialize the cell as `_:label`, which the VALUES/DataBlock grammar does not
        // admit — a conforming endpoint syntax-errors the request, and under SILENT
        // that degrades to the join identity: a silent wrong answer.
        let posts = AtomicUsize::new(0);
        let captured = Mutex::new(String::new());
        let source = HttpRemoteQuerySource::new(answer_with(|request: HttpExchangeRequest<'_>| {
            posts.fetch_add(1, Ordering::Relaxed);
            *captured.lock().expect("lock") = query_text(&request).to_owned();
            Ok(br#"{"head":{"vars":["x","bn"]},"results":{"bindings":[
                {"x":{"type":"uri","value":"http://example.org/remoteX"},
                 "bn":{"type":"uri","value":"http://example.org/notOurBlank"}}
            ]}}"#
                .to_vec())
        }));
        let result = run_with_source(
            &local_with_blank(),
            &source,
            "SELECT * WHERE { ?s <http://example.org/hasAnon> ?bn \
             LATERAL { SERVICE <http://example.org/ep> { ?x <http://example.org/rel> ?bn } } }",
        )
        .expect("a forwarded blank-node pushdown must be stripped, never refused");
        assert_eq!(
            posts.load(Ordering::Relaxed),
            1,
            "the request must actually be issued, not refused locally"
        );
        let text = captured.lock().expect("lock").clone();
        assert!(
            !text.contains("_:"),
            "no blank-node cell may reach the wire: {text}"
        );
        assert!(
            !text.contains("VALUES {  }") && !text.contains("VALUES { }"),
            "no empty VALUES block may reach the wire either: {text}"
        );
        // The remote's row does not (and cannot) carry OUR blank node, so the LATERAL
        // compatibility merge — not the forwarded restriction — is what filters it to
        // zero rows: the local merge, not the dropped pushdown, is what keeps this correct.
        assert_eq!(row_strings(&result), Vec::<Vec<String>>::new());
    }

    #[test]
    fn forwarded_service_text_keeps_iri_and_literal_pushdown() {
        // Same LATERAL/SERVICE shape, but the outer-bound variable is an IRI: the
        // pushdown restriction is legal syntax and must survive forwarding — the
        // sanitizer targets blank-node cells only, not every injected restriction.
        let posts = AtomicUsize::new(0);
        let captured = Mutex::new(String::new());
        let source = HttpRemoteQuerySource::new(answer_with(|request: HttpExchangeRequest<'_>| {
            posts.fetch_add(1, Ordering::Relaxed);
            *captured.lock().expect("lock") = query_text(&request).to_owned();
            Ok(br#"{"head":{"vars":["x"]},"results":{"bindings":[]}}"#.to_vec())
        }));
        let _ = run_with_source(
            &local_with_iri(),
            &source,
            "SELECT * WHERE { ?s <http://example.org/hasTarget> ?t \
             LATERAL { SERVICE <http://example.org/ep> { ?x <http://example.org/rel> ?t } } }",
        )
        .expect("query");
        assert_eq!(
            posts.load(Ordering::Relaxed),
            1,
            "the request must actually be issued"
        );
        let text = captured.lock().expect("lock").clone();
        assert!(
            text.contains("VALUES") && text.contains("<http://example.org/t>"),
            "the IRI pushdown restriction must survive forwarding: {text}"
        );
    }

    #[test]
    fn sanitize_forwarded_body_strips_a_ground_triple_containing_a_blank_node() {
        // Unit test on the sanitizer directly: a Values cell that is not itself a blank
        // node, but a GROUND TRIPLE whose subject is one, must still be found and its
        // whole column stripped — `GroundTerm::Triple` nests, and the walk must follow it.
        let pattern = GraphPattern::Join {
            left: Child::new(GraphPattern::Bgp {
                patterns: vec![TriplePattern {
                    subject: TermPattern::Variable(Variable::new("s")),
                    predicate: NamedNodePattern::NamedNode(NamedNode::new_unchecked(
                        "http://example.org/p",
                    )),
                    object: TermPattern::Variable(Variable::new("o")),
                }],
            }),
            right: Child::new(GraphPattern::Values {
                variables: vec![Variable::new("t"), Variable::new("k")],
                bindings: vec![vec![
                    Some(GroundTerm::Triple(Child::new(GroundTriple {
                        subject: GroundTerm::BlankNode(BlankNode::new("b1")),
                        predicate: NamedNode::new_unchecked("http://example.org/embeds"),
                        object: GroundTerm::NamedNode(NamedNode::new_unchecked(
                            "http://example.org/o",
                        )),
                    }))),
                    Some(GroundTerm::NamedNode(NamedNode::new_unchecked(
                        "http://example.org/keep",
                    ))),
                ]],
            }),
        };
        let sanitized = sanitize_forwarded_body(&pattern);
        let GraphPattern::Join { right, .. } = &sanitized else {
            panic!("expected a Join, got {sanitized:?}");
        };
        let GraphPattern::Values {
            variables,
            bindings,
        } = right.as_ref()
        else {
            panic!("expected the right operand to remain a Values node, got {right:?}");
        };
        assert_eq!(
            variables,
            &vec![Variable::new("k")],
            "the ?t column (its cell embeds a blank node) must be stripped, ?k kept"
        );
        assert_eq!(
            bindings,
            &vec![vec![Some(GroundTerm::NamedNode(NamedNode::new_unchecked(
                "http://example.org/keep"
            )))]]
        );
    }

    #[test]
    fn sanitize_forwarded_body_collapses_an_all_blank_values_out_of_its_join() {
        // The all-columns-stripped case: `Join(leaf, Values { bn -> _:blank })` must
        // collapse to `leaf` alone, never serialize as `Join(leaf, VALUES { })` — which
        // is not valid SPARQL as a standalone group graph pattern element.
        let leaf = GraphPattern::Bgp {
            patterns: vec![TriplePattern {
                subject: TermPattern::Variable(Variable::new("x")),
                predicate: NamedNodePattern::NamedNode(NamedNode::new_unchecked(
                    "http://example.org/rel",
                )),
                object: TermPattern::Variable(Variable::new("bn")),
            }],
        };
        let pattern = GraphPattern::Join {
            left: Child::new(leaf.clone()),
            right: Child::new(GraphPattern::Values {
                variables: vec![Variable::new("bn")],
                bindings: vec![vec![Some(GroundTerm::BlankNode(BlankNode::new("bn")))]],
            }),
        };
        let sanitized = sanitize_forwarded_body(&pattern);
        assert_eq!(
            sanitized, leaf,
            "an all-columns-stripped injected Values must collapse out of the Join entirely"
        );
    }

    /// A one-row block binding `?t` to a quoted triple — a cell Values Insertion joins in
    /// because no expression constant can spell it, and one sanitizing keeps.
    fn triple_block() -> GraphPattern {
        let iri = |local: &str| NamedNode::new_unchecked(format!("http://example.org/{local}"));
        GraphPattern::Values {
            variables: vec![Variable::new("t")],
            bindings: vec![vec![Some(GroundTerm::Triple(Child::new(GroundTriple {
                subject: GroundTerm::NamedNode(iri("a")),
                predicate: iri("knows"),
                object: GroundTerm::NamedNode(iri("x")),
            })))]],
        }
    }

    /// `pattern` with `block` joined beside every filter whose inner pattern is itself
    /// filtered — the shape Values Insertion builds for an outer filter reading `?t` —
    /// and, when `inner_reads` is set, beneath every inner filter too (the shape it builds
    /// for a filter reading `?t` itself).
    fn inject(pattern: &GraphPattern, block: &GraphPattern, inner_reads: bool) -> GraphPattern {
        match pattern {
            GraphPattern::Filter { expr, inner } => {
                let inner = inject(inner, block, inner_reads);
                let inner = match inner {
                    GraphPattern::Filter { expr, inner } => {
                        let inner = if inner_reads {
                            GraphPattern::Join {
                                left: inner,
                                right: Child::new(block.clone()),
                            }
                        } else {
                            inner.into_inner()
                        };
                        GraphPattern::Join {
                            left: Child::new(GraphPattern::Filter {
                                expr,
                                inner: Child::new(inner),
                            }),
                            right: Child::new(block.clone()),
                        }
                    }
                    other => other,
                };
                GraphPattern::Filter {
                    expr: expr.clone(),
                    inner: Child::new(inner),
                }
            }
            GraphPattern::Graph { name, inner } => GraphPattern::Graph {
                name: name.clone(),
                inner: Child::new(inject(inner, block, inner_reads)),
            },
            GraphPattern::Join { left, right } => GraphPattern::Join {
                left: Child::new(inject(left, block, inner_reads)),
                right: Child::new(inject(right, block, inner_reads)),
            },
            other => other.clone(),
        }
    }

    /// `n` nested `GRAPH` groups, each filtered twice; the outer filter reads `?t`, the
    /// inner one reads it only when `inner_reads` is set.
    fn doubly_filtered_body(n: usize, inner_reads: bool) -> GraphPattern {
        let inner_filter = if inner_reads {
            "!BOUND(?t)"
        } else {
            "?o != <http://example.org/x>"
        };
        let mut body = "?s <http://example.org/knows> ?o".to_owned();
        for _ in 0..n {
            body = format!(
                "GRAPH <http://example.org/g> {{ ?s <http://example.org/knows> ?o . {body} \
                 FILTER({inner_filter}) FILTER(!BOUND(?t)) }}"
            );
        }
        let query = purrdf_sparql_algebra::SparqlParser::new()
            .parse_query(&format!("SELECT * WHERE {{ {body} }}"))
            .expect("the source body is admitted");
        let purrdf_sparql_algebra::Query::Select {
            pattern: GraphPattern::ProjectStar { inner, .. },
            ..
        } = query
        else {
            panic!("a SELECT with its projection");
        };
        inner.into_inner()
    }

    /// Whether the parser admits `pattern`'s forwarded text.
    fn forwarded_text_is_admitted(pattern: &GraphPattern) -> Result<(), String> {
        let text = purrdf_sparql_algebra::pattern_to_select_query(pattern);
        purrdf_sparql_algebra::SparqlParser::new()
            .parse_query(&text)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    /// How deeply `pattern`'s forwarded text nests braces: the most `{` open at once.
    fn forwarded_brace_depth(pattern: &GraphPattern) -> usize {
        let text = purrdf_sparql_algebra::pattern_to_select_query(pattern);
        let (mut open, mut deepest) = (0_usize, 0_usize);
        for byte in text.bytes() {
            match byte {
                b'{' => {
                    open += 1;
                    deepest = deepest.max(open);
                }
                b'}' => open = open.saturating_sub(1),
                _ => {}
            }
        }
        deepest
    }

    #[test]
    fn a_block_joined_beside_filters_is_forwarded_beneath_them_and_admitted() {
        // 120 nested groups, admitted as written. Joined beside each group's filters, the
        // block would force a brace per group — twice the nesting; moved beneath the
        // filters, which do not read `?t`, it is written flat.
        let injected = inject(&doubly_filtered_body(120, false), &triple_block(), false);
        let sanitized = sanitize_forwarded_body(&injected);
        forwarded_text_is_admitted(&sanitized).expect("forwarded beneath the filters");
        assert!(
            forwarded_brace_depth(&injected) > forwarded_brace_depth(&sanitized),
            "the block beside the filters nests deeper than beneath them"
        );
        // The one level's shape: the block is joined to the triple, under both filters.
        let GraphPattern::Graph { inner, .. } = &sanitized else {
            panic!("the outermost group is a GRAPH");
        };
        let GraphPattern::Filter { inner, .. } = &**inner else {
            panic!("the outer filter stays outermost");
        };
        let GraphPattern::Filter { inner, .. } = &**inner else {
            panic!("the inner filter is directly beneath it");
        };
        assert!(
            matches!(&**inner, GraphPattern::Join { right, .. } if **right == triple_block()),
            "the block is joined beneath both filters: {inner:?}"
        );
    }

    #[test]
    fn a_block_a_filter_reads_is_not_moved_past_it_and_is_joined_once() {
        // The inner filter reads `?t`, so Values Insertion joined the block beneath it as
        // well: the outer block stops at that filter, where every row already binds `?t`
        // to the block's value, and joining it again there would be the identity.
        let injected = inject(&doubly_filtered_body(120, true), &triple_block(), true);
        let sanitized = sanitize_forwarded_body(&injected);
        forwarded_text_is_admitted(&sanitized).expect("forwarded without the repeated block");
        assert!(
            forwarded_brace_depth(&injected) > forwarded_brace_depth(&sanitized),
            "the block beside the reading filter nests deeper than the text without it"
        );
        let GraphPattern::Graph { inner, .. } = &sanitized else {
            panic!("the outermost group is a GRAPH");
        };
        let GraphPattern::Filter { inner, .. } = &**inner else {
            panic!("the outer filter stays outermost");
        };
        let GraphPattern::Filter { inner, .. } = &**inner else {
            panic!("the reading filter is directly beneath it, not behind a second block");
        };
        assert!(
            matches!(&**inner, GraphPattern::Join { right, .. } if **right == triple_block()),
            "the reading filter keeps its own block: {inner:?}"
        );

        // The valid neighbour of the move: a block that a filter reads, with nothing
        // beneath that filter binding it, stays beside the filter — moving it would bind
        // `?t` for a filter that saw it unbound.
        let reader = GraphPattern::Filter {
            expr: purrdf_sparql_algebra::Expression::Bound(Variable::new("t")),
            inner: Child::new(GraphPattern::Bgp {
                patterns: vec![TriplePattern {
                    subject: TermPattern::Variable(Variable::new("s")),
                    predicate: NamedNodePattern::NamedNode(NamedNode::new_unchecked(
                        "http://example.org/knows",
                    )),
                    object: TermPattern::Variable(Variable::new("o")),
                }],
            }),
        };
        let beside = GraphPattern::Join {
            left: Child::new(reader),
            right: Child::new(triple_block()),
        };
        assert_eq!(sanitize_forwarded_body(&beside), beside);
    }
}

/// The forwarded-body sanitizer and the blank-node scan over ground terms, checked
/// against recursive references over generated bodies — the same copy, node for node,
/// and the same count of copied nodes — and on a body a hundred thousand levels deep,
/// on a thread with a 128 KiB stack.
#[cfg(test)]
mod body_walk_tests {
    use purrdf_sparql_algebra::{
        BlankNode, Chain, Child, Expression, GraphPattern, GroundTerm, GroundTriple, Literal,
        NamedNode, NamedNodePattern, PropertyFunctionCall, PropertyPathExpression, TermPattern,
        TriplePattern, Variable,
    };

    use super::{
        ground_term_has_blank_node, join_dropping_empty_values, sanitize_forwarded_body,
        strip_blank_columns,
    };

    const EX: &str = "http://example.org/";
    const DEPTH: usize = 100_000;
    const SMALL_STACK: usize = 128 * 1024;

    /// A deterministic choice sequence with a nesting budget.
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

        fn choose(&mut self, n: usize) -> usize {
            self.state.below_usize(n)
        }

        fn spend(&mut self) -> bool {
            if self.budget == 0 {
                return false;
            }
            self.budget -= 1;
            true
        }
    }

    fn iri(local: &str) -> NamedNode {
        NamedNode::new_unchecked(format!("{EX}{local}"))
    }

    // ── The recursive references ───────────────────────────────────────────────────

    fn reference_sanitize(pattern: &GraphPattern) -> GraphPattern {
        purrdf_sparql_algebra::NodeRef::Pattern(pattern).for_each_child(|child| {
            if !matches!(child, purrdf_sparql_algebra::NodeRef::Pattern(_)) {
                crate::op_count::count_copied(child);
            }
        });
        match pattern {
            GraphPattern::Bgp { patterns } => GraphPattern::Bgp {
                patterns: patterns.clone(),
            },
            GraphPattern::Path {
                subject,
                path,
                object,
            } => GraphPattern::Path {
                subject: subject.clone(),
                path: path.clone(),
                object: object.clone(),
            },
            GraphPattern::PropertyFunction(call) => GraphPattern::PropertyFunction(call.clone()),
            GraphPattern::Values {
                variables,
                bindings,
            } => {
                let (variables, bindings) = strip_blank_columns(variables, bindings);
                GraphPattern::Values {
                    variables,
                    bindings,
                }
            }
            GraphPattern::Join { left, right } => {
                let left = reference_sanitize(left);
                let right = reference_sanitize(right);
                join_dropping_empty_values(left, right)
            }
            GraphPattern::Apply {
                left,
                right,
                policy,
            } => GraphPattern::Apply {
                left: Child::new(reference_sanitize(left)),
                right: Child::new(reference_sanitize(right)),
                policy: policy.clone(),
            },
            GraphPattern::LeftJoin {
                left,
                right,
                expression,
            } => GraphPattern::LeftJoin {
                left: Child::new(reference_sanitize(left)),
                right: Child::new(reference_sanitize(right)),
                expression: expression.clone(),
            },
            GraphPattern::Lateral { left, right } => GraphPattern::Lateral {
                left: Child::new(reference_sanitize(left)),
                right: Child::new(reference_sanitize(right)),
            },
            GraphPattern::Filter { expr, inner } => GraphPattern::Filter {
                expr: expr.clone(),
                inner: Child::new(reference_sanitize(inner)),
            },
            GraphPattern::Union { arms } => GraphPattern::Union {
                arms: arms.map_ref(reference_sanitize),
            },
            GraphPattern::Graph { name, inner } => GraphPattern::Graph {
                name: name.clone(),
                inner: Child::new(reference_sanitize(inner)),
            },
            GraphPattern::Extend {
                inner,
                variable,
                expression,
            } => GraphPattern::Extend {
                inner: Child::new(reference_sanitize(inner)),
                variable: variable.clone(),
                expression: expression.clone(),
            },
            GraphPattern::Unfold {
                inner,
                expression,
                element,
                companion,
            } => GraphPattern::Unfold {
                inner: Child::new(reference_sanitize(inner)),
                expression: expression.clone(),
                element: element.clone(),
                companion: companion.clone(),
            },
            GraphPattern::Minus { left, right } => GraphPattern::Minus {
                left: Child::new(reference_sanitize(left)),
                right: Child::new(reference_sanitize(right)),
            },
            GraphPattern::Service {
                name,
                inner,
                silent,
            } => GraphPattern::Service {
                name: name.clone(),
                inner: Child::new(reference_sanitize(inner)),
                silent: *silent,
            },
            GraphPattern::OrderBy { inner, expression } => GraphPattern::OrderBy {
                inner: Child::new(reference_sanitize(inner)),
                expression: expression.clone(),
            },
            GraphPattern::Project { inner, variables } => GraphPattern::Project {
                inner: Child::new(reference_sanitize(inner)),
                variables: variables.clone(),
            },
            GraphPattern::ProjectStar { inner, variables } => GraphPattern::ProjectStar {
                inner: Child::new(reference_sanitize(inner)),
                variables: variables.clone(),
            },
            GraphPattern::Distinct { inner } => GraphPattern::Distinct {
                inner: Child::new(reference_sanitize(inner)),
            },
            GraphPattern::Reduced { inner } => GraphPattern::Reduced {
                inner: Child::new(reference_sanitize(inner)),
            },
            GraphPattern::Slice {
                inner,
                start,
                length,
            } => GraphPattern::Slice {
                inner: Child::new(reference_sanitize(inner)),
                start: *start,
                length: *length,
            },
            GraphPattern::Group {
                inner,
                variables,
                aggregates,
            } => GraphPattern::Group {
                inner: Child::new(reference_sanitize(inner)),
                variables: variables.clone(),
                aggregates: aggregates.clone(),
            },
        }
    }

    fn reference_has_blank_node(term: &GroundTerm) -> bool {
        match term {
            GroundTerm::NamedNode(_) | GroundTerm::Literal(_) => false,
            GroundTerm::BlankNode(_) => true,
            GroundTerm::Triple(t) => {
                reference_has_blank_node(&t.subject) || reference_has_blank_node(&t.object)
            }
        }
    }

    // ── Generators ─────────────────────────────────────────────────────────────────

    /// A ground term: an IRI, a literal, a blank node, or a quoted triple whose
    /// positions are ground terms again.
    fn ground(choices: &mut Choices) -> GroundTerm {
        if !choices.spend() {
            return GroundTerm::NamedNode(iri("x"));
        }
        match choices.choose(6) {
            0 | 1 => GroundTerm::NamedNode(iri(["x", "y"][choices.choose(2)])),
            2 => GroundTerm::Literal(Literal::new_simple("lit")),
            3 => GroundTerm::BlankNode(BlankNode::new(format!("b{}", choices.choose(2)))),
            _ => GroundTerm::Triple(Child::new(GroundTriple {
                subject: ground(choices),
                predicate: iri("embeds"),
                object: ground(choices),
            })),
        }
    }

    /// A `VALUES` block of one or two columns and one or two rows, its cells ground
    /// terms or `UNDEF`.
    fn values(choices: &mut Choices) -> GraphPattern {
        let columns = 1 + choices.choose(2);
        let rows = 1 + choices.choose(2);
        let variables: Vec<Variable> = ["t", "k"][..columns]
            .iter()
            .map(|name| Variable::new(*name))
            .collect();
        let bindings = (0..rows)
            .map(|_| {
                (0..columns)
                    .map(|_| (choices.choose(4) != 0).then(|| ground(choices)))
                    .collect()
            })
            .collect();
        GraphPattern::Values {
            variables,
            bindings,
        }
    }

    fn bgp(choices: &mut Choices) -> GraphPattern {
        GraphPattern::Bgp {
            patterns: (0..=choices.choose(2))
                .map(|_| TriplePattern {
                    subject: TermPattern::Variable(Variable::new("s")),
                    predicate: NamedNodePattern::NamedNode(iri("p")),
                    object: TermPattern::Variable(Variable::new(["o", "t"][choices.choose(2)])),
                })
                .collect(),
        }
    }

    /// An expression that may or may not mention the block variables `?t`/`?k` — the
    /// distinction that decides whether a block sinks beneath a filter.
    fn expression(choices: &mut Choices) -> Expression {
        if !choices.spend() {
            return Expression::Variable(Variable::new("o"));
        }
        match choices.choose(5) {
            0 => Expression::Variable(Variable::new(["o", "t", "k"][choices.choose(3)])),
            1 => Expression::Bound(Variable::new(["o", "t"][choices.choose(2)])),
            2 => Expression::Not(Child::new(expression(choices))),
            3 => Expression::Exists(Child::new(pattern(choices))),
            _ => Expression::Literal(Literal::new_simple("c")),
        }
    }

    /// A chain of one to three filters over `inner`.
    fn filtered(choices: &mut Choices, inner: GraphPattern) -> GraphPattern {
        let mut pattern = inner;
        for _ in 0..=choices.choose(3) {
            pattern = GraphPattern::Filter {
                expr: expression(choices),
                inner: Child::new(pattern),
            };
        }
        pattern
    }

    fn pattern(choices: &mut Choices) -> GraphPattern {
        if !choices.spend() {
            return if choices.choose(2) == 0 {
                bgp(choices)
            } else {
                values(choices)
            };
        }
        match choices.choose(16) {
            0 => bgp(choices),
            1 => values(choices),
            2 => GraphPattern::Join {
                left: Child::new(pattern(choices)),
                right: Child::new(pattern(choices)),
            },
            // The shape Values Insertion builds beside a filtered pattern.
            3 => {
                let inner = pattern(choices);
                GraphPattern::Join {
                    left: Child::new(filtered(choices, inner)),
                    right: Child::new(values(choices)),
                }
            }
            4 => GraphPattern::LeftJoin {
                left: Child::new(pattern(choices)),
                right: Child::new(pattern(choices)),
                expression: (choices.choose(2) == 0).then(|| expression(choices)),
            },
            5 => GraphPattern::Lateral {
                left: Child::new(pattern(choices)),
                right: Child::new(pattern(choices)),
            },
            6 => {
                let inner = pattern(choices);
                filtered(choices, inner)
            }
            7 => GraphPattern::Union {
                arms: Chain::new(
                    pattern(choices),
                    pattern(choices),
                    (0..choices.choose(2)).map(|_| pattern(choices)),
                ),
            },
            8 => GraphPattern::Graph {
                name: NamedNodePattern::NamedNode(iri("g")),
                inner: Child::new(pattern(choices)),
            },
            9 => GraphPattern::Extend {
                inner: Child::new(pattern(choices)),
                variable: Variable::new("e"),
                expression: expression(choices),
            },
            10 => GraphPattern::Minus {
                left: Child::new(pattern(choices)),
                right: Child::new(pattern(choices)),
            },
            11 => GraphPattern::Service {
                name: NamedNodePattern::NamedNode(iri("endpoint")),
                inner: Child::new(pattern(choices)),
                silent: choices.choose(2) == 0,
            },
            12 => GraphPattern::Project {
                inner: Child::new(pattern(choices)),
                variables: vec![Variable::new("s")],
            },
            13 => GraphPattern::Slice {
                inner: Child::new(GraphPattern::Distinct {
                    inner: Child::new(pattern(choices)),
                }),
                start: 1,
                length: Some(2),
            },
            14 => GraphPattern::Path {
                subject: TermPattern::Variable(Variable::new("s")),
                path: PropertyPathExpression::NamedNode(iri("p")),
                object: TermPattern::Variable(Variable::new("o")),
            },
            _ => GraphPattern::PropertyFunction(PropertyFunctionCall {
                iri: format!("{EX}rel"),
                subject_args: vec![TermPattern::Variable(Variable::new("s"))],
                object_args: vec![],
            }),
        }
    }

    /// `Join(Bgp, Values { ?bn → _:bn })` — a block sanitizing collapses out — under
    /// `depth` alternating `GRAPH` and `FILTER` wrappers.
    fn deep_body(depth: usize, bottom: GraphPattern) -> GraphPattern {
        let mut body = bottom;
        for level in 0..depth {
            body = if level % 2 == 0 {
                GraphPattern::Graph {
                    name: NamedNodePattern::NamedNode(iri("g")),
                    inner: Child::new(body),
                }
            } else {
                GraphPattern::Filter {
                    expr: Expression::Bound(Variable::new("o")),
                    inner: Child::new(body),
                }
            };
        }
        body
    }

    // ── The tests ──────────────────────────────────────────────────────────────────

    /// The sanitized copy of every generated body is the copy the recursive reference
    /// builds, and building it counts the same copied nodes.
    #[test]
    fn the_sanitizer_agrees_with_its_reference_on_generated_bodies() {
        let mut changed = 0;
        for seed in 0..400_u64 {
            let mut choices = Choices::new(seed);
            let body = pattern(&mut choices);
            crate::op_count::reset();
            let ours = sanitize_forwarded_body(&body);
            let our_counts = crate::op_count::read();
            crate::op_count::reset();
            let theirs = reference_sanitize(&body);
            let their_counts = crate::op_count::read();
            assert_eq!(ours, theirs, "seed {seed}: {body:?}");
            assert_eq!(our_counts, their_counts, "seed {seed}: {body:?}");
            changed += usize::from(ours != body);
        }
        assert!(
            changed > 40 && changed < 360,
            "the generator produces bodies the sanitizer changes and leaves alone \
             ({changed} of 400 changed)"
        );
    }

    /// The blank-node scan answers as its recursive reference does for every generated
    /// ground term.
    #[test]
    fn the_blank_node_scan_agrees_with_its_reference_on_generated_terms() {
        let mut with_blank = 0;
        for seed in 0..400_u64 {
            let mut choices = Choices::new(seed);
            let term = ground(&mut choices);
            let ours = ground_term_has_blank_node(&term);
            assert_eq!(
                ours,
                reference_has_blank_node(&term),
                "seed {seed}: {term:?}"
            );
            with_blank += usize::from(ours);
        }
        assert!(
            with_blank > 40 && with_blank < 360,
            "the generator produces terms with and without blank nodes ({with_blank} of 400)"
        );
    }

    /// A body a hundred thousand wrappers deep is sanitized on a 128 KiB stack: the
    /// injected block at its bottom collapses out and every wrapper is rebuilt; and a
    /// ground quoted triple as deep is scanned for the blank node at its bottom.
    #[test]
    fn a_hundred_thousand_level_body_is_sanitized_on_a_128_kib_stack() {
        purrdf_stack::on_stack(SMALL_STACK, || {
            let leaf = GraphPattern::Bgp {
                patterns: vec![TriplePattern {
                    subject: TermPattern::Variable(Variable::new("s")),
                    predicate: NamedNodePattern::NamedNode(iri("p")),
                    object: TermPattern::Variable(Variable::new("bn")),
                }],
            };
            let injected = GraphPattern::Join {
                left: Child::new(leaf.clone()),
                right: Child::new(GraphPattern::Values {
                    variables: vec![Variable::new("bn")],
                    bindings: vec![vec![Some(GroundTerm::BlankNode(BlankNode::new("bn")))]],
                }),
            };
            let body = deep_body(DEPTH, injected);
            let sanitized = sanitize_forwarded_body(&body);
            assert_eq!(sanitized, deep_body(DEPTH, leaf));

            let mut with_blank = GroundTerm::BlankNode(BlankNode::new("deep"));
            let mut without = GroundTerm::NamedNode(iri("deep"));
            for _ in 0..DEPTH {
                for term in [&mut with_blank, &mut without] {
                    let inner = std::mem::replace(term, GroundTerm::NamedNode(iri("x")));
                    *term = GroundTerm::Triple(Child::new(GroundTriple {
                        subject: GroundTerm::NamedNode(iri("x")),
                        predicate: iri("embeds"),
                        object: inner,
                    }));
                }
            }
            assert!(ground_term_has_blank_node(&with_blank));
            assert!(!ground_term_has_blank_node(&without));
        })
        .expect("spawn");
    }
}

#[cfg(test)]
mod response_identity_tests {
    use super::{RemoteError, ResolvedBindings, ServiceRequest, ServiceResolver, ingest};
    use crate::eval::{EvalCtx, Outcome, evaluate_query, materialize_solutions, minted_label};
    use core::convert::Infallible;
    use core::ops::ControlFlow;
    use purrdf_core::backend::TermFactory as _;
    use purrdf_core::{BlankScope, RdfDatasetBuilder, TermBox, TermValue};
    use purrdf_sparql_algebra::{
        BlankNode, Child, GraphPattern, GroundTerm, Query, SparqlParser, Variable,
    };
    use std::collections::BTreeSet;

    fn blank_occurrences(value: &TermValue) -> Vec<(String, BlankScope)> {
        let mut identities = Vec::new();
        let complete = value.visit_blank_identities(|label, scope| {
            identities.push((label.to_owned(), scope));
            ControlFlow::<Infallible>::Continue(())
        });
        assert_eq!(complete, ControlFlow::Continue(()));
        identities
    }

    struct OneBlankResponse {
        variable: &'static str,
    }

    impl ServiceResolver for OneBlankResponse {
        fn resolve(&self, _: ServiceRequest<'_>) -> Result<ResolvedBindings, RemoteError> {
            Ok(ResolvedBindings {
                variables: vec![Variable::new(self.variable)],
                rows: vec![vec![Some(TermValue::blank("shared"))]],
                cell_limit_exceeded_at: None,
            })
        }
    }

    #[test]
    fn response_identity_partitions_survive_bare_quoted_and_composite_cells() {
        let dataset = RdfDatasetBuilder::new().freeze().expect("empty dataset");
        let shared = TermValue::Blank {
            label: "shared".to_owned(),
            scope: BlankScope(4),
        };
        let other = TermValue::Blank {
            label: "other".to_owned(),
            scope: BlankScope(4),
        };
        let same_label_other_scope = TermValue::Blank {
            label: "shared".to_owned(),
            scope: BlankScope(5),
        };
        let quoted = TermValue::Triple {
            s: TermBox::new(shared.clone()),
            p: TermBox::new(TermValue::iri("http://example.org/p")),
            o: TermBox::new(TermValue::Triple {
                s: TermBox::new(other),
                p: TermBox::new(TermValue::iri("http://example.org/p")),
                o: TermBox::new(shared.clone()),
            }),
        };
        let shared_token = BlankScope(4).qualify_label("shared").into_owned();
        let other_token = BlankScope(4).qualify_label("other").into_owned();
        let reserved_prefix = format!("{}5_", purrdf_core::blank_label::ESCAPE_MARKER);
        for (datatype, lexical) in [
            (
                purrdf_cdt::CDT_LIST,
                format!(
                    "[_:{shared_token}, [_:{other_token}], \
                     {{'again': _:{shared_token}}}, '_:opaque']"
                ),
            ),
            (
                purrdf_cdt::CDT_MAP,
                format!(
                    "{{'first': _:{shared_token}, 'nested': [_:{other_token}], \
                     'again': _:{shared_token}, 'opaque': '_:opaque'}}"
                ),
            ),
        ] {
            for prefix in [None, Some(reserved_prefix.as_str())] {
                let mut ctx = EvalCtx::new(dataset.as_ref());
                if let Some(prefix) = prefix {
                    ctx = ctx.with_bnode_mint_prefix(prefix).expect("valid prefix");
                }
                let row = vec![
                    Some(shared.clone()),
                    Some(quoted.clone()),
                    Some(TermValue::typed_literal(lexical.clone(), datatype)),
                    Some(same_label_other_scope.clone()),
                    None,
                    Some(TermValue::simple_literal("_:opaque")),
                ];
                let resolved = ResolvedBindings {
                    variables: [
                        "bare",
                        "quoted",
                        "composite",
                        "other_scope",
                        "unbound",
                        "text",
                    ]
                    .map(Variable::new)
                    .to_vec(),
                    rows: vec![row.clone(), row],
                    cell_limit_exceeded_at: None,
                };
                let (seq, tripped) = ingest(resolved, &mut ctx).expect("response admitted");
                assert!(tripped.is_none());
                let (variables, rows) = materialize_solutions(&seq, &ctx).expect("response values");
                assert_eq!(
                    variables,
                    [
                        "bare",
                        "quoted",
                        "composite",
                        "other_scope",
                        "unbound",
                        "text"
                    ]
                );
                assert_eq!(rows.len(), 2, "duplicate response rows retain multiplicity");
                assert_eq!(rows[0], rows[1]);
                assert_eq!(rows[0][4], None);
                assert_eq!(rows[0][5], Some(TermValue::simple_literal("_:opaque")));

                let bare = blank_occurrences(rows[0][0].as_ref().expect("bare blank"));
                let quoted = blank_occurrences(rows[0][1].as_ref().expect("quoted triple"));
                let composite = blank_occurrences(rows[0][2].as_ref().expect("composite"));
                let scoped = blank_occurrences(rows[0][3].as_ref().expect("other scope"));
                assert_eq!(bare.len(), 1);
                assert_eq!(scoped.len(), 1);
                assert_eq!(quoted.len(), 3);
                assert_eq!(composite, quoted);
                assert_eq!(quoted[0], bare[0]);
                assert_eq!(quoted[2], bare[0]);
                assert_ne!(quoted[1], bare[0]);
                assert_ne!(scoped[0], bare[0]);
                assert_ne!(scoped[0], quoted[1]);
                for (_, scope) in bare.iter().chain(&quoted).chain(&composite).chain(&scoped) {
                    assert_eq!(*scope, BlankScope::DEFAULT);
                }
                let TermValue::Literal {
                    lexical_form,
                    datatype: actual_datatype,
                    ..
                } = rows[0][2].as_ref().expect("composite literal")
                else {
                    panic!("a composite remains a literal");
                };
                assert_eq!(actual_datatype, datatype);
                assert!(lexical_form.contains("'_:opaque'"));
            }
        }
    }

    #[test]
    fn union_service_responses_retain_distinct_identities_when_forking_is_requested() {
        let dataset = RdfDatasetBuilder::new().freeze().expect("empty dataset");
        let source = OneBlankResponse { variable: "remote" };
        let query = SparqlParser::new()
            .parse_query(
                "SELECT DISTINCT ?remote WHERE { \
                 { SERVICE <http://example.org/left> { ?remote <http://example.org/p> ?o } } \
                 UNION \
                 { SERVICE <http://example.org/right> { ?remote <http://example.org/p> ?o } } }",
            )
            .expect("SERVICE UNION query");
        for force_parallel in [false, true] {
            let _parallel = crate::parallel::force_parallel_for_test(force_parallel);
            let mut ctx = EvalCtx::new(dataset.as_ref()).with_remote(&source);
            let Outcome::Solutions(seq) = evaluate_query(&query, &mut ctx).expect("SERVICE UNION")
            else {
                panic!("SELECT produces solutions");
            };
            let (variables, rows) = materialize_solutions(&seq, &ctx).expect("response values");
            assert_eq!(variables, ["remote"]);
            assert_eq!(
                rows.len(),
                2,
                "DISTINCT retains both independent response blanks"
            );
            let identities: BTreeSet<_> = rows
                .iter()
                .map(|row| {
                    assert_eq!(row.len(), 1);
                    let identities = blank_occurrences(row[0].as_ref().expect("remote blank"));
                    assert_eq!(identities.len(), 1);
                    identities[0].clone()
                })
                .collect();
            assert_eq!(identities.len(), 2);
            assert!(
                identities
                    .iter()
                    .all(|(_, scope)| *scope == BlankScope::DEFAULT)
            );
        }
    }

    #[test]
    fn late_concrete_values_cannot_capture_an_earlier_service_response_blank() {
        let dataset = RdfDatasetBuilder::new().freeze().expect("empty dataset");
        let source = OneBlankResponse { variable: "fresh" };
        for prefix in [None, Some("caller_")] {
            let mut query = SparqlParser::new()
                .parse_query(
                    "SELECT ?fresh ?existing WHERE { \
                     SERVICE <http://example.org/remote> { ?fresh <http://example.org/p> ?o } \
                     FILTER(?fresh != ?existing) }",
                )
                .expect("SERVICE inequality query");
            let Query::Select {
                pattern: GraphPattern::Project { inner, .. },
                ..
            } = &mut query
            else {
                panic!("SELECT projection");
            };
            let GraphPattern::Filter { inner, .. } = &mut **inner else {
                panic!("inequality FILTER");
            };
            let concrete = minted_label(prefix, "service", 1);
            *inner = Child::new(GraphPattern::Join {
                left: inner.clone(),
                right: Child::new(GraphPattern::Values {
                    variables: vec![Variable::new("existing")],
                    bindings: vec![vec![Some(GroundTerm::BlankNode(BlankNode::new(&concrete)))]],
                }),
            });
            for raw_entry in [false, true] {
                let mut ctx = EvalCtx::new(dataset.as_ref()).with_remote(&source);
                if let Some(prefix) = prefix {
                    ctx = ctx.with_bnode_mint_prefix(prefix).expect("valid prefix");
                }
                let seq = if raw_entry {
                    crate::eval::eval(query.pattern(), &mut ctx).expect("raw SERVICE pattern")
                } else {
                    let Outcome::Solutions(seq) =
                        evaluate_query(&query, &mut ctx).expect("SERVICE query")
                    else {
                        panic!("SELECT produces solutions");
                    };
                    seq
                };
                let (variables, rows) = materialize_solutions(&seq, &ctx).expect("response values");
                assert_eq!(variables, ["fresh", "existing"]);
                assert_eq!(
                    rows.len(),
                    1,
                    "freshness makes the inequality accept its row"
                );
                assert_eq!(rows[0].len(), 2);
                assert_eq!(rows[0][1], Some(TermValue::blank(&concrete)));
                assert_ne!(rows[0][0], rows[0][1]);
                let fresh = blank_occurrences(rows[0][0].as_ref().expect("fresh response blank"));
                assert_eq!(fresh.len(), 1);
                assert_eq!(fresh[0].1, BlankScope::DEFAULT);
                assert!(fresh[0].0.starts_with(prefix.unwrap_or_default()));
            }
        }
    }

    #[test]
    fn separate_responses_avoid_local_callback_and_prior_mint_identities() {
        const PREFIX: &str = "caller_";
        let callback_label = minted_label(Some(PREFIX), "service", 1);
        let dataset_label = minted_label(Some(PREFIX), "service", 2);
        let embedded_label = minted_label(Some(PREFIX), "service", 3);
        let mut builder = RdfDatasetBuilder::new();
        let subject = builder.intern_iri("http://example.org/local").unwrap();
        let predicate = builder.intern_iri("http://example.org/p").unwrap();
        let bare = builder
            .intern_value(&TermValue::blank(&dataset_label))
            .unwrap();
        let embedded = builder
            .intern_value(&TermValue::typed_literal(
                format!("[[_:{embedded_label}]]"),
                purrdf_cdt::CDT_LIST,
            ))
            .unwrap();
        builder.push_quad(subject, predicate, bare, None).unwrap();
        builder
            .push_quad(subject, predicate, embedded, None)
            .unwrap();
        let dataset = builder.freeze().expect("local graph");
        let mut ctx = EvalCtx::new(dataset.as_ref())
            .with_bnode_mint_prefix(PREFIX)
            .expect("valid caller prefix");
        let callback_value = TermValue::Triple {
            s: TermBox::new(TermValue::blank(&callback_label)),
            p: TermBox::new(TermValue::iri("http://example.org/p")),
            o: TermBox::new(TermValue::typed_literal(
                format!("[[_:{callback_label}]]"),
                purrdf_cdt::CDT_LIST,
            )),
        };
        ctx.scratch
            .try_intern(dataset.as_ref(), callback_value)
            .expect("callback value retained");
        let local_mint = ctx
            .try_mint_blank_label("service")
            .expect("local source readable")
            .expect("ungoverned local mint");
        let mut occupied: BTreeSet<_> = [callback_label, dataset_label, embedded_label, local_mint]
            .map(|label| (label, BlankScope::DEFAULT))
            .into_iter()
            .collect();
        assert_eq!(
            occupied.len(),
            4,
            "a local mint avoids all existing identities"
        );

        let shared = TermValue::Blank {
            label: "shared".to_owned(),
            scope: BlankScope(3),
        };
        let shared_token = BlankScope(3).qualify_label("shared").into_owned();
        let other_token = BlankScope(3).qualify_label("other").into_owned();
        let row = vec![
            Some(shared.clone()),
            Some(TermValue::Blank {
                label: "shared".to_owned(),
                scope: BlankScope(4),
            }),
            Some(TermValue::Triple {
                s: TermBox::new(shared),
                p: TermBox::new(TermValue::iri("http://example.org/p")),
                o: TermBox::new(TermValue::Blank {
                    label: "other".to_owned(),
                    scope: BlankScope(3),
                }),
            }),
            Some(TermValue::typed_literal(
                format!("[_:{shared_token}, [_:{other_token}], _:{shared_token}]"),
                purrdf_cdt::CDT_LIST,
            )),
            None,
            Some(TermValue::iri("http://example.org/constant")),
        ];
        let resolved = ResolvedBindings {
            variables: [
                "bare",
                "scoped",
                "quoted",
                "composite",
                "unbound",
                "constant",
            ]
            .map(Variable::new)
            .to_vec(),
            rows: vec![row.clone(), row],
            cell_limit_exceeded_at: None,
        };
        for _ in 0..3 {
            let (seq, tripped) = ingest(resolved.clone(), &mut ctx).expect("response admitted");
            assert!(tripped.is_none());
            let (variables, rows) = materialize_solutions(&seq, &ctx).expect("response values");
            assert_eq!(
                variables,
                [
                    "bare",
                    "scoped",
                    "quoted",
                    "composite",
                    "unbound",
                    "constant"
                ]
            );
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0], rows[1]);
            assert_eq!(rows[0][4], None);
            assert_eq!(
                rows[0][5],
                Some(TermValue::iri("http://example.org/constant"))
            );
            let identities: BTreeSet<_> = rows[0]
                .iter()
                .flatten()
                .flat_map(blank_occurrences)
                .collect();
            assert_eq!(
                identities.len(),
                3,
                "the source has exactly three identities"
            );
            assert!(identities.is_disjoint(&occupied));
            assert!(identities.iter().all(|(label, scope)| {
                label.starts_with(PREFIX) && *scope == BlankScope::DEFAULT
            }));
            let bare = blank_occurrences(rows[0][0].as_ref().expect("bare blank"));
            let quoted = blank_occurrences(rows[0][2].as_ref().expect("quoted triple"));
            let composite = blank_occurrences(rows[0][3].as_ref().expect("composite"));
            assert_eq!(quoted[0], bare[0]);
            assert_eq!(
                composite,
                [bare[0].clone(), quoted[1].clone(), bare[0].clone()]
            );
            occupied.extend(identities);
        }
        assert_eq!(
            occupied.len(),
            13,
            "three independent responses add three identities each"
        );
    }

    #[test]
    fn surplus_response_cells_do_not_allocate_discarded_identities() {
        let dataset = RdfDatasetBuilder::new().freeze().expect("empty dataset");
        let mut ctx = EvalCtx::new(dataset.as_ref());
        let before_counter = ctx.bnode_counter;
        let before_bytes = ctx.scratch.minted_bytes();
        let resolved = ResolvedBindings {
            variables: Vec::new(),
            rows: vec![
                vec![Some(TermValue::blank("discarded"))],
                vec![Some(TermValue::typed_literal(
                    "[[_:discarded_composite]]",
                    purrdf_cdt::CDT_LIST,
                ))],
            ],
            cell_limit_exceeded_at: None,
        };
        let (seq, tripped) = ingest(resolved, &mut ctx).expect("zero-width response admitted");
        assert!(tripped.is_none());
        let (variables, rows) = materialize_solutions(&seq, &ctx).expect("empty response rows");
        assert_eq!(variables, [] as [String; 0]);
        assert_eq!(rows, [Vec::<Option<TermValue>>::new(), Vec::new()]);
        assert_eq!(ctx.bnode_counter, before_counter);
        assert_eq!(ctx.scratch.minted_bytes(), before_bytes);
    }

    #[test]
    fn response_ingest_walks_a_hundred_thousand_level_value_on_small_stack() {
        const LEVELS: usize = 100_000;
        purrdf_stack::on_stack(128 * 1024, || {
            let dataset = RdfDatasetBuilder::new().freeze().expect("empty dataset");
            let mut ctx = EvalCtx::new(dataset.as_ref());
            let mut value = TermValue::typed_literal("[_:deep, [_:deep]]", purrdf_cdt::CDT_LIST);
            for _ in 0..LEVELS {
                value = TermValue::Triple {
                    s: TermBox::new(TermValue::iri("http://example.org/s")),
                    p: TermBox::new(TermValue::iri("http://example.org/p")),
                    o: TermBox::new(value),
                };
            }
            let resolved = ResolvedBindings {
                variables: vec![Variable::new("value")],
                rows: vec![vec![Some(value)]],
                cell_limit_exceeded_at: None,
            };
            let (seq, tripped) = ingest(resolved, &mut ctx).expect("deep response admitted");
            assert!(tripped.is_none());
            let (variables, rows) = materialize_solutions(&seq, &ctx).expect("deep response value");
            assert_eq!(variables, ["value"]);
            assert_eq!(rows.len(), 1);
            let value = rows[0][0].as_ref().expect("deep value");
            assert_eq!(
                value.fold(|_| 0_usize, |s, p, o| 1 + s.max(p).max(o)),
                LEVELS
            );
            let identities = blank_occurrences(value);
            assert_eq!(identities.len(), 2);
            assert_eq!(identities[0], identities[1]);
            assert_eq!(identities[0].1, BlankScope::DEFAULT);
        })
        .expect("the thread starts");
    }
}
