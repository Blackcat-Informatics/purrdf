// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! SPARQL 1.1 **UPDATE** evaluation over a [`MutableDataset`].
//!
//! `eval_update` applies a parsed [`Update`] to a copy-on-write
//! [`MutableDataset`] in request order — each operation observes the effects of the
//! earlier ones through the shared `m`. The engine seam ([`engine`](crate::engine))
//! drives this; the read query path is unchanged.
//!
//! # Doctrine / boundary decisions
//!
//! - **Selected graph existence.** Explicit [`GraphExistenceMode::Implicit`]
//!   keeps the existing row-driven policy: `CREATE GRAPH` is a no-op success and
//!   `CLEAR` ≡ `DROP`. Missing inputs do not fail under this policy. The one carve-out
//!   is a graph the INPUT declared empty (a TriG `GRAPH <g> {}`): it keeps existing,
//!   through any request that does not touch it, until an operation empties it —
//!   `DROP`/`CLEAR` of it (by name, `NAMED` or `ALL`), `MOVE` from it, `COPY`/`MOVE`
//!   onto it from an empty source, or the removal of the last quad it was given.
//!   Every such graph, like every graph whose last quad an operation removes, is then
//!   gone from the request's snapshots, from `GRAPH ?g`, and from the frozen result.
//!   The default [`GraphExistenceMode::RememberEmpty`] uses the same registry to retain an empty
//!   slot after `CLEAR` or last-row removal. `CREATE` registers a slot and refuses a
//!   duplicate; `DROP` and a `MOVE` source withdraw it. An admitted transfer or a
//!   successful `LOAD` establishes its named destination even when empty. Missing
//!   named inputs fail before mutation, except under `SILENT`. Self `COPY`/`MOVE`
//!   remain unconditional no-ops; self `ADD` admits its source first in remembered
//!   mode. The mandatory default graph is always present under either policy.
//! - **Snapshot per WHERE op + value-space round-trip.** A `DELETE/INSERT … WHERE`
//!   evaluates its `WHERE` against a *frozen snapshot* of the current effective set
//!   (`m.snapshot_view()`), retaining the immutable base and freezing only its delta. Each
//!   solution term is resolved to a dataset-independent [`TermValue`] (the template
//!   helpers do this), so the resulting quads stay valid after the snapshot is
//!   dropped and are applied back to `m` by value. DELETE is applied before INSERT
//!   (SPARQL §3.1.3), per solution row.
//! - **`WITH` / `USING` active dataset.** `WITH <g>` scopes the `WHERE` default graph
//!   to `g` (and is the default target for template quads). `USING` / `USING NAMED`
//!   build a custom `WHERE` active dataset (§3.1.3): when present they replace `WITH`'s
//!   effect on the `WHERE` (but `WITH` still targets the templates). A `USING` IRI that
//!   names no graph contributes nothing (never an error).
//! - **Blank nodes.** `INSERT DATA` blanks are minted fresh, ONE shared blank-map
//!   for the whole op (they co-refer within the op). `DELETE DATA` is blank-free (a
//!   parser invariant). Template (`DELETE`/`INSERT … WHERE`) blanks are minted fresh
//!   per solution row, exactly like `CONSTRUCT`. All of this mints from ONE
//!   monotonic counter threaded across the whole request (`eval_update`'s
//!   `bnode_counter`), never reset between operations, so a `_:b` label in one
//!   operation is a distinct blank from the same label in another operation
//!   (SPARQL 1.1 Update §4.1.1 / §19.6).
//! - **`LOAD` host seam.** The core is network-free. `LOAD <iri>` needs a host
//!   [`GraphResolver`] to fetch + parse the source into a frozen dataset — the
//!   request's own ([`QueryOptions::load`]) when it names one, otherwise the engine's.
//!   With no resolver, or when the resolver fails ([`LoadError`]), `LOAD` fails;
//!   `LOAD SILENT` succeeds with nothing loaded (SPARQL 1.1 Update §3.1.4) and records
//!   the failure on the request's evidence.
//!
//! # Governors: what an UPDATE is charged for, and why a trip applies nothing
//!
//! An UPDATE runs under the same [`GovernorState`] a governed query runs under, threaded in
//! through the engine seam's evaluation config, and a trip leaves this module as a typed
//! governor rather than as a stringly diagnostic.
//!
//! Two kinds of work are charged, because an UPDATE does two kinds of work:
//!
//! - The `WHERE` clause of a `DELETE/INSERT` is evaluated through an [`EvalCtx`] carrying
//!   the request's governors, so it charges and stops **exactly** as the same pattern
//!   inside a governed `SELECT` does — the same fuel, the same intermediate-cell peak, the
//!   same scratch bytes, the same admission refusal.
//! - The **mutation itself** is charged per quad, at
//!   [`ChargePoint::UpdateMutatedQuad`]. This is not decoration. `CLEAR ALL`, `MOVE`,
//!   `COPY`, `ADD`, `LOAD` and the two `DATA` forms do work proportional to the *store*,
//!   and none of it enters the evaluator — so a ceiling that only bound the `WHERE` would
//!   be one an entire half of the UPDATE surface could never reach, on exactly the
//!   operations whose cost is unbounded by the request text.
//!
//! The stop signal is polled before each operation and immediately before the `LOAD` host
//! seam issues I/O.
//!
//! ## A trip applies nothing
//!
//! `m` **is** mutated incrementally, both within an operation and across the operations of
//! a request: operation N+1 must observe operation N's effects (SPARQL 1.1 Update §3.1), so
//! there is no version of this loop in which earlier operations are held back, and a bulk
//! operation that trips part-way through has already written part of itself. None of that
//! is a rollback problem, because none of it is visible.
//!
//! [`MutableDataset`] is a copy-on-write **branch** off the caller's frozen base, and
//! `crate::engine` publishes it back with a single `m.freeze()` assignment that happens on
//! the success path and nowhere else. Every non-success exit — a diagnostic or a governor
//! trip — simply drops `m`, and dropping a branch is the rollback: the caller's
//! `Arc<RdfDataset>` was never written, so it is the same handle it was before, not merely
//! an equal one. Whatever a half-run operation had reached is dropped with it.
//!
//! Nothing here therefore needs a snapshot/restore of its own, and adding one would be a
//! second, weaker copy of a guarantee the branch already gives structurally. It is also why
//! charging *before* applying a batch is a courtesy rather than a correctness requirement:
//! it wastes less work on a request that is going to be discarded, and discards it either
//! way.

use std::ops::ControlFlow;
use std::sync::Arc;

use purrdf_core::{
    BlankScope, DatasetMut, GraphExistenceMode, GraphMatchValue, MutableDataset, QuadValues,
    RdfDataset, RdfDiagnostic, RecordValues, ResourceDimension, TermValue, TrippedGovernor,
};
use purrdf_sparql_algebra::{
    GraphTarget, GraphUpdateOperation, NamedNodePattern, QuadPattern, Update, UsingClause,
};

use crate::DetHashMap;
use crate::convert::named_node_to_value;
use crate::dataset_spec::ActiveDataset;
use crate::engine::{QueryOptions, apply_query_options};
use crate::eval::{AdmittedRequest, EvalCtx, StandpointPredicates, admit_version, eval_evaluated};
use crate::governor::{ChargePoint, GovernorState, StopSignal};
use crate::plan_cache::BoundedOrderCache;
use crate::solution::{Solution, VarSchema};
use crate::template::{
    TripleOrdinal, destination_mint_prefix, instantiate_ground_term, instantiate_predicate,
    instantiate_term, positionally_ill_formed, resolve_triple, template_has_blank_node,
};

/// Why an UPDATE request stopped before applying.
///
/// The two arms are genuinely different events and the caller acts on them differently, so
/// they are not one type with a string in it. A [`Self::Failed`] says the request could not
/// be carried out — it is malformed, or it asked for a host seam that is not there. A
/// [`Self::Tripped`] says the request was *fine* and a resource ceiling stopped it; the
/// remedy is a larger budget, and the caller needs the [`TrippedGovernor`] to know which
/// ceiling to raise. Rendering the second as an `RdfDiagnostic` with a formatted message —
/// which is what this path used to do, on a branch nothing could reach — throws that away
/// and tells the caller the engine misbehaved.
///
/// Either arm applies **nothing**: see the module docs.
#[derive(Debug)]
pub(crate) enum UpdateAbort {
    /// The request could not be carried out.
    Failed(RdfDiagnostic),
    /// A governor stopped the request. Only reachable when a [`GovernorState`] was
    /// threaded in through [`UpdateEvalConfig::governors`].
    Tripped(TrippedGovernor),
}

thin_rust_error::variant_from!(UpdateAbort {
    Failed(RdfDiagnostic),
});

/// Refuse a mutation whose quad carries a non-absolute IRI, reporting the workspace's
/// shared [`purrdf_core::IriError::diagnostic_code`] spelling.
///
/// A SPARQL IRI is resolved against `BASE` while the request is parsed, so a
/// well-formed request cannot reach this. It is still checked rather than assumed:
/// `INSERT DATA` is a genuine ingress into the store, and the absoluteness invariant
/// is enforced where terms ENTER the store, not where we believe they came from.
fn execution_abort(
    error: &crate::EvalError,
    governors: Option<&Arc<GovernorState>>,
) -> UpdateAbort {
    if let Some(tripped) = governors.and_then(|state| state.tripped()) {
        return UpdateAbort::Tripped(tripped);
    }
    UpdateAbort::Failed(RdfDiagnostic::error(
        crate::engine::eval_diagnostic_code(error, "native-sparql-update-eval"),
        error.to_string(),
    ))
}

fn insertion_abort(error: purrdf_iri::IriReadError) -> UpdateAbort {
    let diagnostic = match error {
        purrdf_iri::IriReadError::Lexical(err) => RdfDiagnostic::error(
            err.diagnostic_code(),
            format!("UPDATE cannot insert a quad carrying a non-absolute IRI: {err}"),
        ),
        purrdf_iri::IriReadError::Storage(error) => error.into(),
    };
    UpdateAbort::Failed(diagnostic)
}

/// The engine-level WHERE-evaluation config threaded into UPDATE, mirroring the
/// query path's `EvalCtx` build (order cache + standpoint predicate table) so a
/// `DELETE/INSERT … WHERE` evaluates identically to a `SELECT`.
pub(crate) struct UpdateEvalConfig<'e> {
    pub(crate) xpath_regex: Option<crate::xpath_regex::Selection>,
    pub(crate) standpoint_predicates: Option<&'e Arc<StandpointPredicates>>,
    pub(crate) order_cache: &'e BoundedOrderCache,
    /// This request's live governor accounting, or `None` for an ungoverned request.
    ///
    /// `None` is not "unbounded": it is the *absence* of the state, which is what keeps an
    /// ungoverned UPDATE byte-for-byte the execution it was before governors existed —
    /// `EvalCtx` never acquires a governor, so no charge site, no stop poll, and no
    /// truncation channel is reachable. It is also what makes [`UpdateAbort::Tripped`]
    /// structurally impossible on the ungoverned seam.
    pub(crate) governors: Option<&'e Arc<GovernorState>>,
    /// The registries this request's `WHERE` clauses run under: the property-function
    /// registry (read at admission and applied to the `WHERE` [`EvalCtx`] through the
    /// same seam a governed query applies it — see [`apply_query_options`]), the
    /// SHACL-AF function registry, the blank-mint prefix, and the `SERVICE` source a
    /// federated `WHERE` resolves through ([`QueryOptions::remote`]; `None` leaves a
    /// `SERVICE` with no source, exactly as before the field existed). An UPDATE `WHERE` is a
    /// triple-pattern context exactly like a query's, so it takes the identical
    /// [`QueryOptions`] a query takes — [`QueryOptions::EMPTY`] is "configure nothing",
    /// what every UPDATE ran under before this seam existed.
    pub(crate) options: QueryOptions<'e, 'e>,
}

/// Poll the request's stop signal, converting a fired signal into a trip.
///
/// Observe stop at operation, row-mutation, declaration and host boundaries that
/// the query evaluator's own charge-point polling cannot reach. The `LOAD` poll
/// precedes host I/O; bulk declaration polls precede each entry's work.
/// [`StopSignal`](crate::governor::StopSignal) latches by
/// contract, so the trip reported is the one already recorded on the state rather than a
/// fresh derivation of the same condition; that is what keeps a stop that raced some other
/// ceiling reporting one governor rather than two.
fn check_stop(governors: Option<&Arc<GovernorState>>) -> Result<(), UpdateAbort> {
    let Some(state) = governors else {
        return Ok(());
    };
    let Some(cause) = state.poll_stop() else {
        return Ok(());
    };
    // `poll_stop` latched the cause into the state, so `tripped()` is the reported
    // governor; the fallback keeps this a total function and is not reachable through a
    // signal that honours the latching contract.
    Err(UpdateAbort::Tripped(
        state
            .tripped()
            .unwrap_or(TrippedGovernor::Stopped { cause }),
    ))
}

/// Charge the first request a `LOAD` issues to the host, before it is issued. Each further
/// fetch of a redirect chain is charged the same way by the resolver that issues it.
///
/// The same pair the `SERVICE` federation seam charges — the fuel charge point and the
/// [`ResourceDimension::RemoteRequests`] dimension — because it is the same event: the
/// engine handing a dereferenceable IRI to a host and waiting. A caller who bounds how many
/// endpoints a federated query may consult means the same thing by that number when the
/// request is a `LOAD`, and a ceiling that governed one and not the other would be a
/// ceiling whose meaning depended on which clause spelled the fetch.
///
/// This is also the only ceiling that can act on a `LOAD` *before* the network is touched.
/// Fuel cannot: the document's size is unknown until it has been fetched, so the
/// per-quad ingest charge is necessarily after the fact. Bounding the number of fetches is
/// the bound that is knowable in advance, so it is the one taken in advance.
fn charge_host_fetch(governors: Option<&Arc<GovernorState>>) -> Result<(), UpdateAbort> {
    let Some(state) = governors else {
        return Ok(());
    };
    check_stop(governors)?;
    admit_host_fetch(state).map_err(UpdateAbort::Tripped)
}

/// The fuel charge point and the `RemoteRequests` unit of one host fetch.
///
/// A resolver that follows redirects admits each further hop through this same pair
/// ([`GraphResolver::resolve_admitted`]), so for a resolver that admits through it, as
/// `HttpGraphResolver` does, `max_remote_requests` bounds host fetches, not `LOAD`
/// operations. A resolver that overrides only [`GraphResolver::resolve`] is charged once
/// per `LOAD`.
fn admit_host_fetch(state: &GovernorState) -> Result<(), TrippedGovernor> {
    state
        .charge_point_if_engaged(ChargePoint::RemoteRequestIssued)
        .and_then(|()| state.charge_if_engaged(ResourceDimension::RemoteRequests, 1))
}

/// Charge `quads` mutated quads against the request's fuel.
///
/// The one charge site for an UPDATE's RDF row mutations. Graph declarations are
/// metadata and have stop checkpoints rather than quad fuel costs. Charged as a
/// batch rather than a quad at a time wherever the count is
/// known in advance, which is everywhere except the two `DATA` forms (whose quads are
/// instantiated one at a time and may individually be skipped as ill-formed, so charging a
/// batch would charge for quads no operation ever wrote).
///
/// An ungoverned request pays one `Option` test; a request whose fuel is unbounded pays one
/// further array read, through
/// [`charge_if_engaged`](GovernorState::charge_if_engaged)'s short-circuit — the same
/// short-circuit that keeps an ungoverned query costing what it cost before governors
/// existed.
///
/// Saturating rather than wrapping: a store large enough to overflow the product is one no
/// budget could admit anyway, so failing closed at `u64::MAX` is the honest answer.
fn charge_mutations(
    governors: Option<&Arc<GovernorState>>,
    quads: usize,
) -> Result<(), UpdateAbort> {
    let Some(state) = governors else {
        return Ok(());
    };
    // A deadline/cancellation-only request deliberately leaves fuel unbounded, but every
    // mutation boundary must still observe its stop signal.
    check_stop(governors)?;
    let units = u64::try_from(quads)
        .unwrap_or(u64::MAX)
        .saturating_mul(ChargePoint::UpdateMutatedQuad.cost());
    state
        .charge_if_engaged(ResourceDimension::Fuel, units)
        .map_err(UpdateAbort::Tripped)
}

/// Why a [`GraphResolver`] produced no document.
///
/// A document, transport or policy error fails the `LOAD`. It is an
/// error without `SILENT`, and under `LOAD SILENT` a success with nothing loaded, recorded
/// on the request's evidence. [`Self::Governed`] is this request's own stop signal or
/// ceiling and is reported as the governor trip it is, `SILENT` or not. [`Self::Storage`]
/// and a storage refusal in [`Self::Document`] are operational failures that fail the request.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum LoadError {
    /// A native RDF document or snapshot diagnostic.
    Document(RdfDiagnostic),
    /// A host decoder diagnostic whose plain message is the refusal.
    DecodeDiagnostic(RdfDiagnostic),
    /// A non-success HTTP response.
    HttpStatus {
        /// Target IRI of the request.
        iri: String,
        /// Original response status.
        status: crate::HttpStatus,
    },
    /// A redirect response has no Location header.
    MissingLocation {
        /// Target IRI of the request.
        iri: String,
        /// Original redirect status.
        status: crate::HttpStatus,
    },
    /// A successful response has no Content-Type header.
    MissingContentType {
        /// Target IRI of the request.
        iri: String,
        /// Original response status.
        status: crate::HttpStatus,
    },
    /// A redirect would cross the hop limit.
    RedirectLimit {
        /// Target IRI of the request.
        iri: String,
        /// Original redirect status.
        status: crate::HttpStatus,
        /// Location header value.
        location: String,
        /// Number of hops attempted.
        attempted: u32,
        /// Maximum allowed hops.
        limit: u32,
    },
    /// A Location header does not resolve against its response URL.
    Redirect {
        /// Original response URL.
        base: String,
        /// Original redirect status.
        status: crate::HttpStatus,
        /// Location header value.
        location: String,
        /// Native IRI validation or resolution error.
        cause: Box<purrdf_iri::IriError>,
    },
    /// The host cannot allocate a logical exchange identifier.
    ExchangeIdExhausted,
    /// The document could not be fetched: unreachable, refused, an error status, a
    /// timeout of the host's own.
    Transport(String),
    /// The document was fetched and could not be parsed.
    Decode(String),
    /// A service catalog withheld the capability the fetch needed.
    Denied(crate::service::ServiceDenial),
    /// The host refused the fetch by its own policy, naming no catalog capability.
    HostDenied(String),
    /// The host's source answered with something that is not an answer to the request.
    Fault(String),
    /// This request's stop signal fired while the host held the request, or a hop after
    /// the first was refused by the request's `RemoteRequests` ceiling.
    Governed(TrippedGovernor),
    /// A physical storage refusal while the resolver prepared a fetch, such as the
    /// request headers. It is not an HTTP or transport failure, and `LOAD SILENT` does not
    /// absorb it. Reported under the evaluation code `native-sparql-evaluation`.
    Storage(purrdf_lex::allocation::StorageError),
    /// The fetch of the named IRI was redirected and the host could not see the
    /// redirect's status or `Location`: a browser's opaque-redirect response
    /// ([`HttpOutcome::OpaqueRedirect`](crate::remote_http::HttpOutcome::OpaqueRedirect)).
    /// `LOAD` follows a redirect only to a location it can authorize, so it refuses one it
    /// cannot see. Reported under the transport code `native-sparql-load-failed`.
    OpaqueRedirect(String),
}

impl From<RdfDiagnostic> for LoadError {
    fn from(error: RdfDiagnostic) -> Self {
        Self::Document(error)
    }
}

impl LoadError {
    /// The diagnostic code the failure is reported under.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Transport(_)
            | Self::OpaqueRedirect(_)
            | Self::HttpStatus { .. }
            | Self::MissingLocation { .. }
            | Self::RedirectLimit { .. }
            | Self::Redirect { .. } => "native-sparql-load-failed",
            Self::DecodeDiagnostic(cause) | Self::Document(cause)
                if cause.storage_error().is_some() =>
            {
                "native-sparql-evaluation"
            }
            Self::Decode(_)
            | Self::Document(_)
            | Self::DecodeDiagnostic(_)
            | Self::MissingContentType { .. } => "native-sparql-load-decode",
            Self::Denied(_) => "native-sparql-load-denied",
            Self::HostDenied(_) => "native-sparql-load-host-denied",
            Self::Fault(_) | Self::ExchangeIdExhausted => "native-sparql-load-fault",
            Self::Governed(_) => "native-sparql-load-stopped",
            Self::Storage(_) => "native-sparql-evaluation",
        }
    }

    /// The silenced-invocation kind this failure is recorded as under `LOAD SILENT`, or
    /// `None` for a governor trip or storage refusal, which are never silenced.
    const fn silenced_kind(&self) -> Option<purrdf_core::SilencedKind> {
        use purrdf_core::SilencedKind;
        match self {
            Self::Transport(_)
            | Self::OpaqueRedirect(_)
            | Self::HttpStatus { .. }
            | Self::MissingLocation { .. }
            | Self::RedirectLimit { .. }
            | Self::Redirect { .. } => Some(SilencedKind::Transport),
            Self::DecodeDiagnostic(cause) | Self::Document(cause)
                if cause.storage_error().is_some() =>
            {
                None
            }
            Self::Decode(_)
            | Self::Document(_)
            | Self::DecodeDiagnostic(_)
            | Self::MissingContentType { .. } => Some(SilencedKind::Decode),
            Self::Denied(_) => Some(SilencedKind::Denied),
            Self::HostDenied(_) => Some(SilencedKind::HostDenied),
            Self::Fault(_) | Self::ExchangeIdExhausted => Some(SilencedKind::Fault),
            Self::Governed(_) | Self::Storage(_) => None,
        }
    }
}

impl core::fmt::Display for LoadError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::HttpStatus { iri, status } => write!(f, "<{iri}> answered {status}"),
            Self::MissingLocation { iri, status } => {
                write!(f, "<{iri}> answered {status} without a Location")
            }
            Self::MissingContentType { iri, status } => {
                write!(f, "<{iri}> answered {status} without a Content-Type")
            }
            Self::RedirectLimit {
                iri,
                location,
                limit,
                ..
            } => write!(
                f,
                "exceeded {limit} redirect hops; the last, from <{iri}>, named {location:?}"
            ),
            Self::Redirect {
                base,
                location,
                cause,
                ..
            } => write!(
                f,
                "<{base}> redirected to {location:?}, which is not a resolvable IRI: {cause}"
            ),
            Self::ExchangeIdExhausted => crate::EvalError::ExchangeIdExhausted.fmt(f),
            Self::Transport(message) | Self::Decode(message) | Self::Fault(message) => {
                f.write_str(message)
            }
            Self::Denied(denial) => write!(f, "denied: {denial}"),
            Self::HostDenied(message) => write!(f, "the host denied the request: {message}"),
            Self::Governed(governor) => write!(f, "{governor}"),
            Self::Document(error) => error.fmt(f),
            Self::DecodeDiagnostic(cause) => f.write_str(&cause.message),
            Self::Storage(error) => write!(f, "storage refused while preparing the fetch: {error}"),
            Self::OpaqueRedirect(iri) => write!(
                f,
                "<{iri}>: refused an opaque redirect; the host could not see its status or \
                 Location"
            ),
        }
    }
}

thin_rust_error::error_sources!(LoadError,patterns
    Self::Document(error)=>error,
    Self::DecodeDiagnostic(error)=>error,
    Self::Storage(error)=>error,
    Self::Redirect{cause,..}=>&**cause,
);

impl thin_rust_error::StructuredError for LoadError {
    thin_rust_error::error_visit! {
        HttpStatus {iri,status} => "sparql-load-http-status" {"iri"=>Identifier(iri),"status"=>Unsigned(u128::from(status.code()))},
        MissingLocation{iri,status}=>"sparql-load-missing-location"{"iri"=>Identifier(iri),"status"=>Unsigned(u128::from(status.code()))},
        MissingContentType{iri,status}=>"sparql-load-missing-content-type"{"iri"=>Identifier(iri),"status"=>Unsigned(u128::from(status.code()))},
        RedirectLimit{iri,status,location,attempted,limit}=>"sparql-load-redirect-limit"{
            "iri"=>Identifier(iri),"status"=>Unsigned(u128::from(status.code())),"location"=>Text(location),"attempted"=>Unsigned(u128::from(*attempted)),"limit"=>Unsigned(u128::from(*limit)),
        },
        Redirect{base,status,location,cause}=>"sparql-load-redirect"{
            "base"=>Identifier(base),"status"=>Unsigned(u128::from(status.code())),"location"=>Text(location),"cause"=>Cause(&**cause),
        },
        ExchangeIdExhausted=>"sparql-load-exchange-id-exhausted"{},
        Transport(message) => "sparql-load-transport" { "message" => Message(message) },
        Decode(message) => "sparql-load-decode" { "message" => Message(message) },
        DecodeDiagnostic(cause) => "sparql-load-decode-diagnostic" {"cause"=>Cause(cause)},
        Document(cause) => "sparql-load-document" {"cause"=>Cause(cause)},
        Denied(error) => "sparql-load-denied" { "cause" => Cause(error) },
        HostDenied(message) => "sparql-load-host-denied" { "message" => Message(message) },
        Fault(message) => "sparql-load-fault" { "message" => Message(message) },
        Governed(governor) => "sparql-load-governed" { "governor" => Record(governor) },
        Storage(error) => "sparql-load-storage" { "cause" => Cause(error) },
        OpaqueRedirect(iri) => "sparql-load-opaque-redirect" { "iri" => Identifier(iri) },
    }
}

/// One governed request handed to a SPARQL `LOAD` host resolver.
#[derive(Clone, Copy)]
pub struct GraphResolveRequest<'a> {
    /// Absolute source IRI from the parsed `LOAD` operation.
    pub iri: &'a str,
    /// The executing request's latching stop signal, when one was supplied.
    ///
    /// A resolver that can abandon an in-flight fetch should poll it while waiting. The
    /// evaluator also polls immediately after [`GraphResolver::resolve_admitted`] returns, so a
    /// resolver that cannot abandon still cannot publish work completed after a stop.
    pub stop: Option<&'a dyn StopSignal>,
}

impl core::fmt::Debug for GraphResolveRequest<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("GraphResolveRequest")
            .field("iri", &self.iri)
            .field("stop", &self.stop.is_some())
            .finish()
    }
}

/// Host seam for SPARQL `LOAD <iri>`: resolves a source IRI to a frozen dataset.
///
/// The evaluator core is **network-free** (it builds clean for wasm and pulls no
/// HTTP/parse stack). A host that wants `LOAD` to dereference real documents injects
/// a resolver: it is responsible for fetching the IRI and parsing the response into
/// a frozen [`RdfDataset`]. Without a resolver, `LOAD` fails.
///
/// A resolver reports why it produced no document as a [`LoadError`]: a document it
/// could not fetch or parse, a refusal by a catalog or by the host's own policy, or a
/// fault. SPARQL 1.1 Update §3.1.4 has `LOAD SILENT` "still return success" when the
/// operation fails, so under `SILENT` every one of them — and the absence of a resolver
/// — is a success with nothing loaded, recorded on the request's evidence as a
/// [`purrdf_core::SilencedInvocation`]. Two failures are not silenced: this request's own
/// stop signal or ceiling ([`LoadError::Governed`]) and a physical storage refusal
/// ([`LoadError::Storage`]).
pub trait GraphResolver {
    /// Resolve `request.iri` to a frozen dataset.
    ///
    /// # Errors
    ///
    /// The [`LoadError`] that explains why no document was produced.
    fn resolve(&self, request: GraphResolveRequest<'_>) -> Result<Arc<RdfDataset>, LoadError>;

    /// Resolve `request.iri`, admitting every host fetch after the first through
    /// `admission`.
    ///
    /// The evaluator charges the first fetch of a `LOAD` itself. A resolver that issues
    /// further fetches for the same operation, such as the hops of a redirect chain, calls
    /// [`FetchAdmission::admit`] before dispatching each one and returns the trip as
    /// [`LoadError::Governed`], so the request's `RemoteRequests` ceiling bounds host
    /// fetches. The default ignores `admission` and delegates to [`Self::resolve`], which
    /// is right for a resolver that issues exactly one fetch. A resolver that wraps another
    /// forwards this method, not [`Self::resolve`], so the inner resolver's hops are
    /// admitted.
    ///
    /// # Errors
    ///
    /// The [`LoadError`] that explains why no document was produced.
    fn resolve_admitted(
        &self,
        request: GraphResolveRequest<'_>,
        admission: &dyn FetchAdmission,
    ) -> Result<Arc<RdfDataset>, LoadError> {
        let _ = admission;
        self.resolve(request)
    }
}

/// Admits one further host fetch of a `LOAD` against the request's ceilings.
pub trait FetchAdmission {
    /// Charge one host fetch, before it is dispatched.
    ///
    /// # Errors
    ///
    /// The governor trip that refused it.
    fn admit(&self) -> Result<(), TrippedGovernor>;
}

impl<F> FetchAdmission for F
where
    F: Fn() -> Result<(), TrippedGovernor>,
{
    fn admit(&self) -> Result<(), TrippedGovernor> {
        self()
    }
}

/// Apply a parsed [`Update`] to `m` in request order.
///
/// Returns `Ok(())` on success and an [`UpdateAbort`] otherwise: a specific
/// [`RdfDiagnostic`] code on the boundary conditions (an unrecognized `VERSION`, `LOAD`
/// with no resolver, a bad re-key destination, an internal eval error), or the
/// [`TrippedGovernor`] that stopped the request. `resolver` supplies the `LOAD` host seam
/// (see [`GraphResolver`]); with `None` a `LOAD` fails and a `LOAD SILENT` loads nothing.
///
/// On **either** abort, `m` is left in whatever state the operations reached and is
/// expected to be dropped rather than frozen — that discard is the request's rollback, and
/// the module docs explain why it is the whole of it.
///
/// # This is the update-side `VERSION` admission chokepoint
///
/// [`admit_version`] runs FIRST, before `m` is touched at all (not even the blank-mint
/// counter is initialized yet) and before the operation loop starts: an update whose
/// prologue names an unrecognized `VERSION` is refused with no mutation applied, exactly
/// mirroring [`crate::eval::evaluate_query_evaluated`]'s admission of the same declaration
/// on the query side. This function is the single place every UPDATE entry point converges
/// on — [`crate::engine::NativeSparqlEngine::update_with_options`] (the ungoverned seam,
/// which [`crate::engine::NativeSparqlEngine::update`] and the `SparqlEngine::update` trait
/// impl delegate to) and
/// [`crate::engine::NativeSparqlEngine::update_governed`] both call it and nothing else —
/// so admission cannot be bypassed by choosing a different entry point, including the CLI,
/// the C ABI, wasm, and the Python bindings, all of which route through one of those two
/// seams.
// The in-crate callers are the engine UPDATE seams (`engine::update_with_options` and
// `NativeSparqlEngine::update_governed`).
pub(crate) fn eval_update(
    update: &Update,
    m: &mut MutableDataset,
    resolver: Option<&dyn GraphResolver>,
    cfg: &UpdateEvalConfig<'_>,
    mut coordinates: Option<&mut crate::QueryCoordinates>,
) -> Result<(), UpdateAbort> {
    admit_version(AdmittedRequest::Update(update)).map_err(|e| {
        RdfDiagnostic::error(
            crate::engine::eval_diagnostic_code(&e, "native-sparql-update-eval"),
            e.to_string(),
        )
    })?;
    // A single monotonic counter threaded across EVERY operation in this request, so
    // a synthetic blank label minted by operation N can never collide with one minted
    // by operation N+1 — even though each operation's own `_:b` → label map starts
    // empty. Per SPARQL 1.1 Update §4.1.1 / §19.6, a blank-node label is scoped to the
    // single operation (and, inside an INSERT/DELETE … WHERE, freshly per solution
    // row): `_:b` in one operation is a DIFFERENT blank node from `_:b` in another
    // operation of the same request. Resetting the counter per-operation (the
    // previous behaviour) let two operations mint the same synthetic label, so their
    // blanks silently unified in the shared store.
    let mut bnode_counter: u64 = 0;
    // Only a supplied seed owns a request-wide stream. Absence preserves the
    // existing fresh host seed for each WHERE context.
    let mut supplied_rng = cfg.options.entropy_seed;
    let capability = cfg
        .governors
        .map_or_else(crate::WorkspaceCapability::resident, |state| {
            state.workspace_capability().clone()
        });
    let program = {
        let mut frame = crate::workspace::LexicalFrame::new(&capability);
        purrdf_sparql_algebra::identity::update_with_memory(
            update,
            &mut purrdf_lex::allocation::Memory::new(&mut frame),
        )
        .map_err(|error| {
            execution_abort(
                &frame.storage_error(error, "update identity"),
                cfg.governors,
            )
        })?
    };
    for (index, op) in update.operations.iter().enumerate() {
        apply_operation(
            op,
            m,
            resolver,
            cfg,
            &mut bnode_counter,
            &mut supplied_rng,
            UpdateReceipt {
                program: &program,
                operation: index as u64,
                external_source: resolver.is_some(),
                first: coordinates.as_deref_mut(),
            },
        )?;
        // Close the single-operation terminal hole as well as the gap between operations.
        check_stop(cfg.governors)?;
    }
    Ok(())
}

/// Original program and operation ordinal beside the first-context output slot.
struct UpdateReceipt<'a> {
    program: &'a purrdf_hash::hex::Digest32,
    operation: u64,
    external_source: bool,
    first: Option<&'a mut crate::QueryCoordinates>,
}

/// Apply one update operation to `m`. `bnode_counter` is the request-wide monotonic
/// blank-mint counter (see [`eval_update`]) — never reset between operations.
///
/// The stop signal is polled here, before the operation starts, which is the granularity a
/// request has: a fuel ceiling stops an operation *within* itself (every row-mutating operation
/// charges — see [`charge_mutations`]), but a deadline or a cancellation is observed
/// between operations, exactly as the query evaluator observes one between operator
/// boundaries rather than between charge points. Without this poll a cancelled
/// thousand-operation request would run every one of them with a latched signal nobody
/// asked. Polling a latching signal is idempotent and costs an ungoverned request nothing
/// (`governors` is `None`, and the poll returns before touching anything).
fn apply_operation(
    op: &GraphUpdateOperation,
    m: &mut MutableDataset,
    resolver: Option<&dyn GraphResolver>,
    cfg: &UpdateEvalConfig<'_>,
    bnode_counter: &mut u64,
    supplied_rng: &mut Option<u64>,
    receipt: UpdateReceipt<'_>,
) -> Result<(), UpdateAbort> {
    check_stop(cfg.governors)?;
    match op {
        GraphUpdateOperation::InsertData { data } => {
            insert_data(data, m, bnode_counter, cfg.governors)
        }
        GraphUpdateOperation::DeleteData { data } => {
            delete_data(data, m, bnode_counter, cfg.governors)
        }
        GraphUpdateOperation::DeleteInsert {
            delete,
            insert,
            with,
            using,
            pattern,
        } => delete_insert(
            DeleteInsertSpec {
                delete,
                insert,
                with: with.as_ref(),
                using,
                pattern,
            },
            m,
            cfg,
            bnode_counter,
            supplied_rng,
            receipt,
        ),
        GraphUpdateOperation::Load {
            silent,
            source,
            destination,
        } => load(
            *silent,
            source.as_str(),
            destination,
            m,
            resolver,
            cfg,
            bnode_counter,
        ),
        GraphUpdateOperation::Clear { silent, target } => {
            clear_or_drop(target, m, *silent, false, cfg.governors)
        }
        GraphUpdateOperation::Drop { silent, target } => {
            clear_or_drop(target, m, *silent, true, cfg.governors)
        }
        GraphUpdateOperation::Create { silent, graph } => {
            match m.create_named_graph(named_node_to_value(graph)) {
                Ok(_) => Ok(()),
                Err(_) if *silent => Ok(()),
                Err(diagnostic) => Err(diagnostic.into()),
            }
        }
        GraphUpdateOperation::Add {
            silent,
            source,
            destination,
        } => graph_op_add(source, destination, m, *silent, cfg.governors),
        GraphUpdateOperation::Move {
            silent,
            source,
            destination,
        } => graph_op_move(source, destination, m, *silent, cfg.governors),
        GraphUpdateOperation::Copy {
            silent,
            source,
            destination,
        } => graph_op_copy(source, destination, m, *silent, cfg.governors),
    }
}

// ── INSERT DATA / DELETE DATA ────────────────────────────────────────────────

/// `INSERT DATA`: instantiate each quad (variable-free by parser invariant) with ONE
/// shared blank-map (blanks co-refer within the op) and insert the result.
///
/// DATA never queries the dataset, so it takes the snapshot-free ground path: no
/// `m.freeze()` (which would compact the whole base+delta for nothing) and no
/// `EvalCtx`. Blanks mint from the request-wide `counter` (see [`eval_update`]), so
/// this op's labels never collide with another operation's.
fn insert_data(
    data: &[QuadPattern],
    m: &mut MutableDataset,
    counter: &mut u64,
    governors: Option<&Arc<GovernorState>>,
) -> Result<(), UpdateAbort> {
    let prefix = template_has_blank_node(data)
        .then(|| mutable_mint_prefix(m, None))
        .flatten();
    let mut blanks: crate::template::TemplateBlanks = crate::template::TemplateBlanks::default();
    for qp in data {
        if let Some(q) = instantiate_ground_quad(qp, &mut blanks, counter, prefix.as_deref()) {
            // Charged per quad rather than per operation because an ill-formed template
            // quad is skipped rather than inserted (§16.2), and fuel counts what the store
            // actually did.
            charge_mutations(governors, 1)?;
            m.insert(q).map_err(insertion_abort)?;
        }
    }
    Ok(())
}

/// `DELETE DATA`: instantiate each quad (variable-free AND blank-free — parser
/// guaranteed) and remove the result. Snapshot-free, like [`insert_data`].
fn delete_data(
    data: &[QuadPattern],
    m: &mut MutableDataset,
    counter: &mut u64,
    governors: Option<&Arc<GovernorState>>,
) -> Result<(), UpdateAbort> {
    let mut blanks: crate::template::TemplateBlanks = crate::template::TemplateBlanks::default();
    for qp in data {
        if let Some(q) = instantiate_ground_quad(qp, &mut blanks, counter, None) {
            charge_mutations(governors, 1)?;
            m.remove(&q);
        }
    }
    Ok(())
}

// ── DELETE / INSERT … WHERE ──────────────────────────────────────────────────

/// The DELETE/INSERT/WITH/USING/WHERE fields of a `GraphUpdateOperation::DeleteInsert`,
/// bundled so [`delete_insert`] stays under clippy's argument-count ceiling.
#[derive(Clone, Copy)]
struct DeleteInsertSpec<'a> {
    delete: &'a [QuadPattern],
    insert: &'a [QuadPattern],
    with: Option<&'a purrdf_sparql_algebra::NamedNode>,
    using: &'a [UsingClause],
    pattern: &'a purrdf_sparql_algebra::GraphPattern,
}

/// `DELETE { ... } INSERT { ... } WHERE { ... }` and its shorthands.
fn delete_insert(
    spec: DeleteInsertSpec<'_>,
    m: &mut MutableDataset,
    cfg: &UpdateEvalConfig<'_>,
    bnode_counter: &mut u64,
    supplied_rng: &mut Option<u64>,
    mut receipt: UpdateReceipt<'_>,
) -> Result<(), UpdateAbort> {
    let DeleteInsertSpec {
        delete,
        insert,
        with,
        using,
        pattern,
    } = spec;
    // The WITH graph is the default target for delete/insert quads whose own
    // QuadPattern.graph is None (template target — independent of the WHERE dataset).
    let with_value = with.map(named_node_to_value);

    let snap = m.snapshot_view()?;

    // The `prepare_for`-equivalent for an UPDATE's `WHERE`: an UPDATE `WHERE` is a
    // triple-pattern context exactly like a query's, so a registered relation's
    // predicate is admitted and feasibility-ordered here exactly as it would be in a
    // governed `SELECT` — before this operation's mutation, or its governor charges,
    // read a single cell of it. `Ok(None)` (no call node in this pattern — every
    // pattern on a host that has not configured the seam) leaves `pattern` as parsed.
    let planned = crate::property_fn_plan::plan_where_pattern(
        pattern,
        cfg.options.property_functions(),
        cfg.options.aggregates(),
        // An UPDATE's `WHERE` is evaluated as written, with no substitution channel to
        // promise anything through, so nothing is assumed bound that the pattern does
        // not bind itself.
        &crate::DetHashSet::default(),
    )
    .map_err(|e| {
        let code = e.diagnostic_code().to_owned();
        let message = e.to_string();
        RdfDiagnostic::from_native_error(code, message, e).unwrap_or_else(RdfDiagnostic::from)
    })?;
    let pattern: &purrdf_sparql_algebra::GraphPattern = planned.as_ref().unwrap_or(pattern);

    // The `WHERE` is held to the stack it is evaluated on, as a query's pattern is.
    crate::governor::soundness::validate_graph_pattern_depth(pattern).map_err(|e| {
        RdfDiagnostic::error(
            crate::engine::eval_diagnostic_code(&e, "native-sparql-update-eval"),
            e.to_string(),
        )
    })?;

    // Select before construction: a supplied coordinate must not touch the
    // corresponding host source. UPDATE retains its resident storage contract.
    let now = crate::engine::prepare_coordinate_now(
        cfg.options.now,
        &crate::WorkspaceCapability::resident(),
    )
    .map_err(|error| {
        RdfDiagnostic::error(
            crate::engine::eval_diagnostic_code(&error, "native-sparql-update-eval"),
            error.to_string(),
        )
    })?;
    let seed = match *supplied_rng {
        Some(seed) => seed,
        None => crate::clock::entropy_seed().map_err(|missing| {
            let error = crate::EvalError::from(missing);
            RdfDiagnostic::error(
                crate::engine::eval_diagnostic_code(&error, "native-sparql-update-eval"),
                error.to_string(),
            )
        })?,
    };
    let mut ctx = EvalCtx::at(&snap, now, seed).with_bounded_order_cache(cfg.order_cache);
    ctx.xpath_regex = cfg.xpath_regex;
    // The property-function registry, the SHACL-AF function registry, the
    // blank-mint prefix and the `SERVICE` source, applied through the SAME seam a
    // governed/ungoverned query applies them — see `crate::engine::apply_query_options`.
    // This is what lets a call node reach evaluation at all: without it `ctx` carries no
    // registry and every call in this `WHERE` hard-errors "no property function is
    // registered", regardless of whether one was configured for the request. The same
    // holds for a `SERVICE` in this `WHERE`: it federates through the request's source
    // or, with none, fails exactly as a source-less query's does.
    let mut ctx = apply_query_options(ctx, &cfg.options)
        .map_err(crate::engine::EvaluationFailure::into_diagnostic)?;
    // The request's governors, so the `WHERE` charges and stops exactly as the same
    // pattern would inside a governed `SELECT`. Without this the ceilings a caller set
    // would bound their queries and silently not bound their mutations.
    if let Some(state) = cfg.governors {
        ctx = ctx.with_governors(Arc::clone(state));
    }
    if let Some(preds) = cfg.standpoint_predicates {
        ctx = ctx.with_shared_standpoint_predicates(Arc::clone(preds));
    }
    // Seed the WHERE/template context from the request-wide counter (never reset
    // between operations — see `eval_update`) and hand it back below, so blanks
    // minted by this operation (template blanks, `BNODE()`, `rdf:List` cells) stay
    // disjoint from every other operation's in the same request.
    ctx.bnode_counter = *bnode_counter;
    // The counter separates this request's mints; the namespace also separates
    // them from the destination, including earlier requests and LOAD operations.
    // Reuse the registry-aware stateful-effect test: a pure, blank-free update
    // neither inventories destination identities nor allocates a mint namespace.
    if (template_has_blank_node(insert) || !ctx.pattern_is_parallel_safe(pattern))
        && let Some(prefix) = mutable_mint_prefix(m, cfg.options.bnode_mint_prefix)
    {
        ctx = ctx.with_bnode_mint_prefix(&prefix).map_err(|error| {
            RdfDiagnostic::error(
                crate::engine::eval_diagnostic_code(&error, "native-sparql-update-eval"),
                error.to_string(),
            )
        })?;
    }

    // Scope the WHERE active dataset (§3.1.3): USING (if present) builds a custom
    // dataset and replaces WITH's effect on the WHERE; otherwise WITH scopes the WHERE
    // default graph; otherwise the dataset under mutation. An absent USING/WITH graph
    // contributes nothing (matches nothing) — never an error.
    ctx.active_dataset = if !using.is_empty() {
        ActiveDataset::from_using(using, &snap)
    } else if let Some(g) = &with_value {
        ActiveDataset::with_default_graph(&snap, g)
    } else {
        ActiveDataset::store_default()
    };

    // Each WHERE observes the actual snapshot after prior operations. The full
    // program and ordinal distinguish identical bodies in different operations;
    // observers receive every context while governed results retain the first.
    const UPDATE_CONTEXT: purrdf_hash::Domain =
        purrdf_hash::Domain::new(b"purrdf-sparql-eval/update-context/v1");
    let mut request = purrdf_hash::blake3::Streaming::<1024>::new();
    request.update(UPDATE_CONTEXT.as_bytes());
    request.update(receipt.program.as_bytes());
    request.update(&receipt.operation.to_le_bytes());
    request.update(&ctx.bnode_counter.to_le_bytes());
    let capture_first = receipt
        .first
        .as_deref()
        .is_some_and(|value| matches!(value, crate::QueryCoordinates::NotStarted));
    if capture_first && let Some(first) = receipt.first.as_deref_mut() {
        *first = crate::QueryCoordinates::started(
            &ctx.now,
            ctx.rng_state,
            cfg.options.now.is_some(),
            cfg.options.entropy_seed.is_some(),
        )
        .map_err(|error| {
            RdfDiagnostic::error(
                crate::engine::eval_diagnostic_code(&error, "native-sparql-update-eval"),
                error.to_string(),
            )
        })?;
    }
    let captured = crate::engine::coordinates::capture_request(
        &ctx,
        *request.finalize().as_bytes(),
        &cfg.options,
        receipt.external_source,
        if capture_first {
            crate::engine::coordinates::Consumer::Retained
        } else {
            crate::engine::coordinates::Consumer::Discarded
        },
    )
    .map_err(|error| execution_abort(&error, cfg.governors))?;
    if capture_first && let Some(first) = receipt.first {
        *first = captured;
    }

    ctx.reserve_concrete_blank_inputs(pattern)
        .map_err(|error| {
            RdfDiagnostic::error(
                crate::engine::eval_diagnostic_code(&error, "native-sparql-update-eval"),
                error.to_string(),
            )
        })?;

    admit_where(
        pattern,
        &snap,
        &ctx.active_dataset,
        cfg.governors,
        cfg.options.property_functions(),
    )?;

    // A truncated `WHERE` must apply NO mutation: a half-applied UPDATE is not an
    // incomplete result, it is a corrupt store. Refusing the whole operation is the only
    // sound reading — and the certified partial rows the query path would hand back are
    // deliberately dropped here rather than reported, because there is no sound use for
    // them: instantiating a template from "some of the answers" is exactly the half-applied
    // mutation this refuses. What crosses is the typed governor, so the caller learns which
    // ceiling to raise.
    //
    // Nothing has been written to `m` at this point (the mutations below are collected
    // first), so this return needs no undo of its own.
    let tree = crate::plan::Tree::build(pattern);
    ctx.install_plan(&tree);
    let seq = eval_evaluated(pattern, &mut ctx)
        .map_err(|e| {
            RdfDiagnostic::error(
                crate::engine::eval_diagnostic_code(&e, "native-sparql-update-eval"),
                e.to_string(),
            )
        })?
        .into_complete(|truncation| UpdateAbort::Tripped(truncation.tripped()))?;
    let schema = seq.schema.clone();

    // Each DELETE/INSERT template quad's column ordinals, resolved ONCE against
    // `schema` — the schema is a plan constant for this whole operation, so this
    // is the row loop's `index_of` cost paid exactly once per template position,
    // not once per (row, position) pair. See `QuadOrdinal`'s doc comment.
    let delete_ordinals: Vec<QuadOrdinal> =
        delete.iter().map(|qp| resolve_quad(qp, &schema)).collect();
    let insert_ordinals: Vec<QuadOrdinal> =
        insert.iter().map(|qp| resolve_quad(qp, &schema)).collect();

    // Collect the mutations BEFORE touching `m`, so the snapshot stays valid for the
    // value resolution. DELETE before INSERT per row (SPARQL §3.1.3).
    let mut to_remove = Vec::new();
    let mut to_insert = Vec::new();
    // Blank-label maps are reset PER ROW (template blanks co-refer within a row, are
    // distinct across rows) but the allocation is hoisted: `.clear()` reuses the
    // capacity instead of allocating a fresh map for every solution.
    let mut del_blanks: crate::template::TemplateBlanks =
        crate::template::TemplateBlanks::default();
    let mut ins_blanks: crate::template::TemplateBlanks =
        crate::template::TemplateBlanks::default();
    for row in &seq.rows {
        del_blanks.clear();
        for (qp, ordinal) in delete.iter().zip(&delete_ordinals) {
            let instantiated = instantiate_quad_with_default(
                qp,
                ordinal,
                row,
                &mut del_blanks,
                &mut ctx,
                with_value.as_ref(),
            )
            .map_err(|error| {
                RdfDiagnostic::error(
                    crate::engine::eval_diagnostic_code(&error, "native-sparql-update-eval"),
                    error.to_string(),
                )
            })?;
            if let Some(tripped) = ctx.expression_barrier.observed() {
                return Err(UpdateAbort::Tripped(tripped));
            }
            if let Some(q) = instantiated {
                observe_staged_mutation(
                    cfg.governors,
                    to_remove.len().saturating_add(to_insert.len()),
                )?;
                to_remove.push(q);
            }
        }
        ins_blanks.clear();
        for (qp, ordinal) in insert.iter().zip(&insert_ordinals) {
            let instantiated = instantiate_quad_with_default(
                qp,
                ordinal,
                row,
                &mut ins_blanks,
                &mut ctx,
                with_value.as_ref(),
            )
            .map_err(|error| {
                RdfDiagnostic::error(
                    crate::engine::eval_diagnostic_code(&error, "native-sparql-update-eval"),
                    error.to_string(),
                )
            })?;
            if let Some(tripped) = ctx.expression_barrier.observed() {
                return Err(UpdateAbort::Tripped(tripped));
            }
            if let Some(q) = instantiated {
                observe_staged_mutation(
                    cfg.governors,
                    to_remove.len().saturating_add(to_insert.len()),
                )?;
                to_insert.push(q);
            }
        }
    }
    *bnode_counter = ctx.bnode_counter;
    if let Some(seed) = supplied_rng {
        *seed = ctx.rng_state;
    }
    drop(ctx);
    drop(snap);

    // The mutation this operation computed, charged as one batch before any of it lands.
    // The `WHERE` that produced it was charged as a query; this is the store's half of the
    // cost, which no ceiling on the `WHERE` bounds — one solution row can instantiate an
    // arbitrarily large template.
    charge_mutations(cfg.governors, to_remove.len() + to_insert.len())?;
    for q in &to_remove {
        m.remove(q);
    }
    for q in to_insert {
        m.insert(q).map_err(insertion_abort)?;
    }
    Ok(())
}

/// Admit one more quad into an UPDATE's all-or-nothing mutation staging area before either
/// staging vector grows. A quad occupies four RDF positions (the graph position is a cell
/// even when it is the default graph), so the query-wide intermediate-cell ceiling also
/// bounds a template that expands one WHERE row into an arbitrarily large mutation batch.
fn observe_staged_mutation(
    governors: Option<&Arc<GovernorState>>,
    already_staged: usize,
) -> Result<(), UpdateAbort> {
    let Some(state) = governors else {
        return Ok(());
    };
    let dimension = ResourceDimension::IntermediateCells;
    if !state.is_engaged_in(dimension) {
        return Ok(());
    }
    let attempted = (already_staged as u64).saturating_add(1).saturating_mul(4);
    state
        .observe_peak(dimension, attempted)
        .map_err(UpdateAbort::Tripped)
}

/// Refuse an UPDATE's `WHERE` whose predicted peak intermediate bag already breaches the
/// caller's intermediate-cell ceiling.
///
/// The mutation-path twin of the query path's admission control
/// (`NativeSparqlEngine::admit`), and it exists for the identical reason: every other
/// governor is a meter, and a meter reports the cross product **after** it is in memory.
/// On `wasm32` that difference is total rather than uncomfortable — an allocation trap
/// aborts the module, so there is no execution left to return an outcome. An UPDATE's
/// `WHERE` builds its bag exactly the way a `SELECT` builds one, so leaving this out would
/// have made "a governed mutation" mean something strictly weaker than "a governed query"
/// on the one platform where the difference is fatal.
///
/// Priced against the operation's own snapshot and active dataset rather than against the
/// request's starting state, because that is the data this `WHERE` will actually read:
/// operation N+1 observes operation N's effects, so a shared pre-flight estimate would be
/// pricing a store that no longer exists.
///
/// The refusal is a [`TrippedGovernor::Refused`] carrying the estimate — never a
/// consumption it did not measure — latched through [`GovernorState::record_trip`] so a
/// stop signal that was already firing keeps precedence and the evidence names one governor
/// rather than two.
fn admit_where<D: purrdf_core::DatasetView + Sync>(
    pattern: &purrdf_sparql_algebra::GraphPattern,
    snap: &D,
    active_dataset: &ActiveDataset<D::Id>,
    governors: Option<&Arc<GovernorState>>,
    relations: &crate::property_fn::PropertyFunctionRegistry<'_>,
) -> Result<(), UpdateAbort> {
    let Some(state) = governors else {
        return Ok(());
    };
    let dimension = ResourceDimension::IntermediateCells;
    if !state.is_engaged_in(dimension) {
        return Ok(());
    }
    let tree = crate::plan::Tree::build(pattern);
    let mut survey = crate::bgp::PlanSurvey::for_shape(tree.shape());
    crate::bgp::survey_pattern_plans_admitted(
        snap,
        active_dataset,
        purrdf_core::GraphMatch::Default,
        pattern,
        // A call node CAN appear here: an UPDATE's `WHERE` is a triple-pattern
        // context exactly like a query's (`delete_insert` already feasibility-orders
        // `pattern` against this same registry through `plan_where_pattern` before
        // this survey runs), so the survey must price the call the same way a
        // governed `SELECT`'s admission does — `relations` is `cfg.options
        // .property_functions`, [`PropertyFunctionRegistry::EMPTY`] on a request
        // that configured no registry.
        relations,
        &mut survey,
        &crate::workspace::QueryWorkspace::resident(),
    )
    .map_err(|e| {
        RdfDiagnostic::error(
            crate::engine::eval_diagnostic_code(&e, "native-sparql-update-eval"),
            e.to_string(),
        )
    })?;
    let estimate = survey.peak_cells();
    let limit = state.limits().get(dimension);
    if estimate <= limit {
        return Ok(());
    }
    Err(UpdateAbort::Tripped(state.record_trip(
        TrippedGovernor::Refused {
            dimension,
            limit,
            estimate,
        },
    )))
}

// ── LOAD ─────────────────────────────────────────────────────────────────────

/// `LOAD [SILENT] <iri> [INTO GRAPH <iri>]`.
///
/// # The stop signal is polled before the host is asked for anything
///
/// This is the one place a nominally governed engine hands control to the host and blocks
/// there: [`GraphResolver::resolve_admitted`] fetches and parses a document, and how long that takes
/// is not the evaluator's to bound. A signal only the evaluator polls is unpollable for
/// exactly as long as the evaluator is not running, which is precisely the window this call
/// occupies — so a cancelled or expired request must be stopped *before* the request is
/// issued, not noticed once it has returned. This is the same rule the `SERVICE` federation
/// seam follows.
///
/// The fetch is also charged as a host request before it is issued (see
/// [`charge_host_fetch`]), which is the only ceiling that can act on a `LOAD` in advance:
/// the ingest is charged per quad, and how many quads there are is the host's answer, not
/// something the request could have declared.
///
/// `SILENT` does **not** launder any of that into a no-op success. `SILENT` is a statement
/// about the *operation* — a source that cannot be fetched, parsed or asked for is not a
/// request failure (SPARQL 1.1 Update §3.1.4) — and it says nothing about the caller's
/// budget. Swallowing a governor here would report a request as fully applied when a
/// ceiling had in fact stopped it, which is the one outcome a governor exists to make
/// impossible. Each failure `SILENT` absorbs is recorded on the request's evidence.
fn load(
    silent: bool,
    source: &str,
    destination: &GraphTarget,
    m: &mut MutableDataset,
    resolver: Option<&dyn GraphResolver>,
    cfg: &UpdateEvalConfig<'_>,
    counter: &mut u64,
) -> Result<(), UpdateAbort> {
    let governors = cfg.governors;
    let Some(resolver) = resolver else {
        if silent && governors.is_none() {
            return Ok(());
        }
        let cause = MissingLoadResolver {
            source: crate::WorkspaceCapability::resident()
                .authored_text(source)
                .map_err(|error| execution_abort(&error, None))?,
        };
        let diagnostic = RdfDiagnostic::error("native-sparql-load-no-resolver", cause.to_string());
        return publish_load_failure(
            governors
                .filter(|_| silent)
                .map(|state| (state.as_ref(), purrdf_core::SilencedKind::Unconfigured)),
            source,
            diagnostic,
            cause,
        );
    };
    check_stop(governors)?;
    charge_host_fetch(governors)?;
    let stop = governors.and_then(|state| state.stop_signal().map(Arc::as_ref));
    let admission = || governors.map_or(Ok(()), |state| admit_host_fetch(state));
    let resolved = resolver.resolve_admitted(GraphResolveRequest { iri: source, stop }, &admission);
    let post_return_trip = check_stop(governors).err();
    let loaded = match resolved {
        Ok(ds) => {
            if let Some(tripped) = post_return_trip {
                return Err(tripped);
            }
            ds
        }
        Err(error) => {
            let kind = error.silenced_kind();
            // A stop wins over failures that cannot be silenced, or would be
            // absorbed. An ordinary reported resolver failure otherwise wins.
            if (kind.is_none() || silent)
                && let Some(tripped) = post_return_trip
            {
                return Err(tripped);
            }
            if let (Some(state), LoadError::Governed(governor)) = (governors, &error) {
                return Err(UpdateAbort::Tripped(state.record_trip(*governor)));
            }
            if silent && kind.is_some() && governors.is_none() {
                return Ok(());
            }
            let diagnostic =
                RdfDiagnostic::error(error.code(), format!("LOAD <{source}>: {error}"));
            return publish_load_failure(
                governors.filter(|_| silent).map(Arc::as_ref).zip(kind),
                source,
                diagnostic,
                error,
            );
        }
    };

    let dest = graph_target_value(destination)?;
    let records = purrdf_core::ir::import::record_values(loaded.as_ref())?;
    // The document's size is the host's to choose, not the request's, so this is the one
    // mutation whose magnitude the caller could not have read off the request text. It is
    // charged before a single quad of it lands.
    charge_mutations(governors, records.len())?;
    let prefix = mutable_mint_prefix(m, cfg.options.bnode_mint_prefix)
        .or_else(|| cfg.options.bnode_mint_prefix.map(str::to_owned));
    let records = fresh_load_records(records, dest.as_ref(), counter, prefix.as_deref())?;
    check_stop(governors)?;
    for record in records {
        m.insert_record(&record)?;
    }
    check_stop(governors)?;
    remember_destination(dest.as_ref(), m)?;
    Ok(())
}

#[derive(Debug)]
struct MissingLoadResolver {
    source: purrdf_lex::allocation::SharedText,
}

impl thin_rust_error::StructuredError for MissingLoadResolver {
    thin_rust_error::error_visit! {
        @record self { source } => "load-resolver-missing" {
            "source" => Identifier(self.source.as_str()),
        }
    }
}

impl core::fmt::Display for MissingLoadResolver {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "LOAD <{}> needs a GraphResolver host seam, none was provided",
            self.source
        )
    }
}

impl std::error::Error for MissingLoadResolver {}

/// Publish the original cause only once the failure or silenced record will be observed.
fn publish_load_failure(
    silenced: Option<(&GovernorState, purrdf_core::SilencedKind)>,
    source: &str,
    diagnostic: RdfDiagnostic,
    cause: impl thin_rust_error::NativeError + 'static,
) -> Result<(), UpdateAbort> {
    let workspace = crate::WorkspaceCapability::resident();
    // A retention refusal must not attempt to admit a second cause.
    let cause = crate::retained::PreparedDiagnosticCause::new(
        cause,
        crate::workspace::LexicalFrame::new(&workspace),
    )
    .and_then(crate::retained::PreparedDiagnosticCause::publish)
    .map_err(|error| execution_abort(&error, None))?;
    let Some((state, kind)) = silenced else {
        return Err(diagnostic
            .with_native_cause(
                cause,
                &mut purrdf_lex::allocation::Memory::new(&mut purrdf_lex::allocation::Resident),
            )
            .map_err(|error| {
                execution_abort(
                    &workspace.storage_error(error, "LOAD diagnostic attachment"),
                    None,
                )
            })?
            .into());
    };
    let target = purrdf_core::SilencedTarget::Load {
        iri: crate::workspace::string(source, "SILENT load source")
            .map_err(|error| execution_abort(&error, None))?,
    };
    state
        .record_silenced_admitted(
            purrdf_core::SilencedInvocation::new(target, kind, diagnostic.message)
                .with_native_cause(cause),
            &workspace,
        )
        .map_err(|error| execution_abort(&error, None))
}

// ── CLEAR / DROP ─────────────────────────────────────────────────────────────

/// Remove every quad of `target`; implicit mode also withdraws its declarations.
///
/// `CLEAR ALL` is the cheapest sentence in SPARQL to write and the most expensive to
/// execute — its cost is the whole store — so it is charged per removed quad like every
/// other mutation.
fn clear_target(
    target: &GraphTarget,
    m: &mut MutableDataset,
    governors: Option<&Arc<GovernorState>>,
) -> Result<(), UpdateAbort> {
    let quads = quads_of_target(target, m);
    charge_mutations(governors, quads.len())?;
    for q in &quads {
        m.remove(q);
    }
    if m.graph_existence() == GraphExistenceMode::Implicit {
        withdraw_declarations(target, m, governors)?;
    }
    Ok(())
}

/// Admit a named input before any mutation. SILENT suppresses only this semantic
/// failure; a governor trip remains a typed abort at its existing polling sites.
fn admit_graph(
    target: &GraphTarget,
    m: &MutableDataset,
    silent: bool,
) -> Result<bool, UpdateAbort> {
    if m.graph_existence() == GraphExistenceMode::RememberEmpty
        && let GraphTarget::Named(name) = target
        && !m.has_named_graph(&named_node_to_value(name))
    {
        if silent {
            return Ok(false);
        }
        return Err(RdfDiagnostic::error(
            "native-sparql-update-graph-missing",
            format!("the named graph <{}> does not exist", name.as_str()),
        )
        .into());
    }
    Ok(true)
}

fn clear_or_drop(
    target: &GraphTarget,
    m: &mut MutableDataset,
    silent: bool,
    drop_graph: bool,
    governors: Option<&Arc<GovernorState>>,
) -> Result<(), UpdateAbort> {
    if !admit_graph(target, m, silent)? {
        return Ok(());
    }
    clear_target(target, m, governors)?;
    if drop_graph && m.graph_existence() == GraphExistenceMode::RememberEmpty {
        withdraw_declarations(target, m, governors)?;
    }
    Ok(())
}

/// An admitted empty transfer or successful LOAD creates its named destination
/// in remembered mode, through the same idempotent declaration home as row ingress.
fn remember_destination(
    destination: Option<&TermValue>,
    m: &mut MutableDataset,
) -> Result<(), UpdateAbort> {
    if m.graph_existence() == GraphExistenceMode::RememberEmpty
        && let Some(graph) = destination
    {
        m.declare_named_graph(graph.clone())?;
    }
    Ok(())
}

/// Withdraw the input declarations of `target`'s named graphs: a graph the input
/// declared empty has no quad for a removal to take, so an operation that removes
/// the graph says so directly (see module docs). The default graph always exists.
fn withdraw_declarations(
    target: &GraphTarget,
    m: &mut MutableDataset,
    governors: Option<&Arc<GovernorState>>,
) -> Result<(), UpdateAbort> {
    match target {
        GraphTarget::Default => {}
        GraphTarget::Named(n) => m.withdraw_graph_declaration(&named_node_to_value(n)),
        GraphTarget::NamedGraphs | GraphTarget::All => {
            m.try_withdraw_named_graph_declarations(|| check_stop(governors))?;
        }
    }
    Ok(())
}

// ── ADD / MOVE / COPY ────────────────────────────────────────────────────────

/// `ADD <source> TO <dest>`: insert source quads re-keyed to dest; dest is NOT
/// cleared and source is NOT removed.
fn graph_op_add(
    source: &GraphTarget,
    destination: &GraphTarget,
    m: &mut MutableDataset,
    silent: bool,
    governors: Option<&Arc<GovernorState>>,
) -> Result<(), UpdateAbort> {
    // Retain the implicit-mode self no-op. Remembered ADD admits the input first,
    // including an absent self target, under the selected missing-input policy.
    if source == destination && m.graph_existence() == GraphExistenceMode::Implicit {
        return Ok(());
    }
    if !admit_graph(source, m, silent)? || source == destination {
        return Ok(());
    }
    let src = records_of_target(source, m)?;
    let dest = graph_target_value(destination)?;
    charge_mutations(governors, src.len())?;
    for mut record in src {
        record.quad.g.clone_from(&dest);
        m.insert_record(&record)?;
    }
    remember_destination(dest.as_ref(), m)?;
    Ok(())
}

/// `COPY <source> TO <dest>`: clear dest, then insert source quads re-keyed to dest.
fn graph_op_copy(
    source: &GraphTarget,
    destination: &GraphTarget,
    m: &mut MutableDataset,
    silent: bool,
    governors: Option<&Arc<GovernorState>>,
) -> Result<(), UpdateAbort> {
    // SPARQL 1.1 Update §3.2.3: COPY where source ≡ destination is a no-op.
    if source == destination {
        return Ok(());
    }
    if !admit_graph(source, m, silent)? {
        return Ok(());
    }
    let dest = graph_target_value(destination)?;
    let src = records_of_target(source, m)?;
    // The destination clear charges its own removals; this charges the copy.
    clear_target(destination, m, governors)?;
    charge_mutations(governors, src.len())?;
    for mut record in src {
        record.quad.g.clone_from(&dest);
        m.insert_record(&record)?;
    }
    remember_destination(dest.as_ref(), m)?;
    Ok(())
}

/// `MOVE <source> TO <dest>`: clear dest, insert source quads re-keyed to dest, then
/// remove the source quads.
fn graph_op_move(
    source: &GraphTarget,
    destination: &GraphTarget,
    m: &mut MutableDataset,
    silent: bool,
    governors: Option<&Arc<GovernorState>>,
) -> Result<(), UpdateAbort> {
    // SPARQL 1.1 Update §3.2.4: MOVE where source ≡ destination is a no-op. This guard is also
    // a correctness requirement, not just an optimization: with source == dest the
    // trailing source-removal below would re-suppress the just-inserted quads and
    // empty the graph.
    if source == destination {
        return Ok(());
    }
    if !admit_graph(source, m, silent)? {
        return Ok(());
    }
    let dest = graph_target_value(destination)?;
    let src = records_of_target(source, m)?;
    // The destination clear charges its own removals; a MOVE then touches every source
    // quad twice — once to write it at the destination, once to remove it from the source
    // — and is charged for both, because both are mutations the store performs.
    clear_target(destination, m, governors)?;
    charge_mutations(governors, src.len().saturating_mul(2))?;
    for record in &src {
        let mut copied = record.clone();
        copied.quad.g.clone_from(&dest);
        m.insert_record(&copied)?;
    }
    for record in &src {
        m.remove_record(record);
    }
    remember_destination(dest.as_ref(), m)?;
    withdraw_declarations(source, m, governors)?;
    Ok(())
}

// ── shared helpers ───────────────────────────────────────────────────────────

/// Apply the shared publication namespace law to a mutable destination without
/// publishing a snapshot or cloning its term payloads.
fn mutable_mint_prefix(destination: &MutableDataset, requested: Option<&str>) -> Option<String> {
    destination_mint_prefix(requested, |prefix| {
        destination
            .visit_blank_identities(|label, scope| {
                if scope == BlankScope::DEFAULT && label.starts_with(prefix) {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            })
            .is_break()
    })
}

/// Instantiate a **variable-free** `DATA` quad (`INSERT DATA` / `DELETE DATA`) into a
/// concrete [`QuadValues`] with no dataset/snapshot. `None` if the triple is
/// positionally ill-formed (§16.2) or — a parser-invariant guard — any position holds
/// a variable. The graph slot is the explicit `GRAPH g { … }` wrapper, else the
/// default graph (DATA has no `WITH`). Blanks mint from the shared `counter`.
fn instantiate_ground_quad(
    qp: &QuadPattern,
    blanks: &mut crate::template::TemplateBlanks,
    counter: &mut u64,
    prefix: Option<&str>,
) -> Option<QuadValues> {
    let s = instantiate_ground_term(&qp.triple.subject, blanks, counter, prefix)?;
    let p = match &qp.triple.predicate {
        NamedNodePattern::NamedNode(n) => named_node_to_value(n),
        NamedNodePattern::Variable(_) => return None,
    };
    let o = instantiate_ground_term(&qp.triple.object, blanks, counter, prefix)?;
    if positionally_ill_formed(&s, &p, &o) {
        return None;
    }
    let g = match &qp.graph {
        Some(NamedNodePattern::NamedNode(n)) => Some(named_node_to_value(n)),
        Some(NamedNodePattern::Variable(_)) => return None,
        None => None,
    };
    Some(QuadValues { s, p, o, g })
}

/// One `QuadPattern`'s column ordinals, resolved once against a fixed
/// [`VarSchema`] — see [`crate::template::TermOrdinal`]'s doc comment for why
/// this is hoisted out of the per-row loop in [`delete_insert`]. `graph` is the
/// ordinal for a `Variable` graph slot only; it is unused (and left `None`, which
/// is harmless because [`instantiate_quad_with_default`] only reads it inside the
/// `Some(NamedNodePattern::Variable(_))` arm) when `qp.graph` is `None` or a
/// ground IRI.
struct QuadOrdinal {
    triple: TripleOrdinal,
    graph: Option<usize>,
}

/// Resolve one `QuadPattern`'s ordinals against `schema`. Called once per
/// template quad, before the row loop.
fn resolve_quad(qp: &QuadPattern, schema: &VarSchema) -> QuadOrdinal {
    QuadOrdinal {
        triple: resolve_triple(&qp.triple, schema),
        graph: match &qp.graph {
            Some(NamedNodePattern::Variable(v)) => schema.index_of(v),
            Some(NamedNodePattern::NamedNode(_)) | None => None,
        },
    }
}

/// Instantiate one solution-driven `QuadPattern` (subject/pred/object + optional
/// graph) into a concrete [`QuadValues`], with a `default_graph` (the WITH graph) used
/// when the pattern's own graph slot is `None`. `None` if any position holds an unbound
/// variable, or the result is positionally ill-formed (a non-IRI/blank asserted
/// subject, a non-IRI predicate, or an ill-formed object triple term), or the graph
/// slot is a variable bound to a non-IRI.
///
/// `ordinal` is `qp`'s [`QuadOrdinal`], resolved once per template — see that
/// type's doc comment.
fn instantiate_quad_with_default<D: purrdf_core::DatasetView + Sync>(
    qp: &QuadPattern,
    ordinal: &QuadOrdinal,
    row: &Solution<D::Id>,
    blanks: &mut crate::template::TemplateBlanks,
    ctx: &mut EvalCtx<'_, D>,
    default_graph: Option<&TermValue>,
) -> Result<Option<QuadValues>, crate::error::EvalError> {
    let Some(s) = instantiate_term(
        &qp.triple.subject,
        &ordinal.triple.subject,
        row,
        blanks,
        ctx,
    )?
    else {
        return Ok(None);
    };
    let Some(p) = instantiate_predicate(&qp.triple.predicate, &ordinal.triple.predicate, row, ctx)?
    else {
        return Ok(None);
    };
    let Some(o) = instantiate_term(&qp.triple.object, &ordinal.triple.object, row, blanks, ctx)?
    else {
        return Ok(None);
    };

    // Positional validity (§16.2 / template rules): an asserted subject that is not
    // an IRI or a blank node, a non-IRI predicate, or an object triple term whose own
    // components are illegal makes the quad ill-formed → skip it (do not error).
    if positionally_ill_formed(&s, &p, &o) {
        return Ok(None);
    }

    // Graph slot: explicit pattern graph → else the WITH default → else None.
    let g = match &qp.graph {
        Some(NamedNodePattern::NamedNode(n)) => Some(named_node_to_value(n)),
        Some(NamedNodePattern::Variable(_)) => {
            let Some(term) = ordinal.graph.and_then(|c| row[c]) else {
                return Ok(None);
            };
            let value = ctx
                .scratch
                .try_value_of(ctx.dataset, term)
                .map_err(crate::error::EvalError::source_read)?;
            // A graph name must be an IRI; a non-IRI binding makes the quad
            // ill-formed → skip.
            if !matches!(value, TermValue::Iri(_)) {
                return Ok(None);
            }
            Some(value)
        }
        None => default_graph.cloned(),
    };

    Ok(Some(QuadValues { s, p, o, g }))
}

/// Snapshot exact physical source records before any destination mutation.
fn records_of_target(
    target: &GraphTarget,
    m: &MutableDataset,
) -> Result<Vec<RecordValues>, RdfDiagnostic> {
    match target {
        GraphTarget::Default => m.records_for_pattern(None, None, None, GraphMatchValue::Default),
        GraphTarget::Named(n) => m.records_for_pattern(
            None,
            None,
            None,
            GraphMatchValue::Named(&named_node_to_value(n)),
        ),
        GraphTarget::NamedGraphs => Ok(m
            .records_for_pattern(None, None, None, GraphMatchValue::Any)?
            .into_iter()
            .filter(|record| record.quad.g.is_some())
            .collect()),
        GraphTarget::All => m.records_for_pattern(None, None, None, GraphMatchValue::Any),
    }
}

/// Translate one resolved document, sharing its fresh identities across every carrier.
/// Source graph names are discarded: only identities referenced by S/P/O are minted.
fn fresh_load_records(
    records: Vec<RecordValues>,
    destination: Option<&TermValue>,
    counter: &mut u64,
    prefix: Option<&str>,
) -> Result<Vec<RecordValues>, RdfDiagnostic> {
    let mut blanks: DetHashMap<(String, BlankScope), String> = DetHashMap::default();
    let mut pairs = Vec::new();
    for record in &records {
        for term in [&record.quad.s, &record.quad.p, &record.quad.o] {
            let _: ControlFlow<()> = term.visit_blank_identities(|label, scope| {
                let pair = (label.to_owned(), scope);
                if !blanks.contains_key(&pair) {
                    blanks.insert(pair.clone(), String::new());
                    pairs.push(pair);
                }
                ControlFlow::Continue(())
            });
        }
    }
    let exhausted = || {
        RdfDiagnostic::error(
            "native-sparql-load-blank-capacity",
            "LOAD document exceeds the remaining request blank-node counter capacity",
        )
    };
    let count = u64::try_from(pairs.len()).map_err(|_| exhausted())?;
    let end = counter.checked_add(count).ok_or_else(exhausted)?;
    for pair in pairs {
        *counter += 1; // The complete batch was admitted above.
        blanks.insert(pair, crate::eval::minted_label(prefix, "c", *counter));
    }
    debug_assert_eq!(*counter, end);
    records
        .into_iter()
        .map(|mut record| {
            record.quad.s = fresh_load_term(record.quad.s, &blanks)?;
            record.quad.p = fresh_load_term(record.quad.p, &blanks)?;
            record.quad.o = fresh_load_term(record.quad.o, &blanks)?;
            record.quad.g = destination.cloned();
            Ok(record)
        })
        .collect()
}

/// Fold nested terms through the existing owner; only genuine blank carriers change.
fn fresh_load_term(
    term: TermValue,
    blanks: &DetHashMap<(String, BlankScope), String>,
) -> Result<TermValue, RdfDiagnostic> {
    use purrdf_core::blank_label::{LabelAlphabet, decode_blank_label, encode_blank_label};
    let missing = || {
        RdfDiagnostic::error(
            "native-sparql-load-blank-map",
            "LOAD blank identity was not admitted into its document map",
        )
    };
    term.try_fold_owned(
        |leaf| match leaf {
            TermValue::Blank { label, scope } => Ok(TermValue::Blank {
                label: blanks.get(&(label, scope)).ok_or_else(missing)?.clone(),
                scope: BlankScope::DEFAULT,
            }),
            TermValue::Literal {
                lexical_form,
                datatype,
                language,
                direction,
            } => {
                let mut failure = None;
                let rewritten = purrdf_core::cdt_blank::rewrite_cdt_blank_terms(
                    &lexical_form,
                    &datatype,
                    &mut |token| {
                        let (label, scope) =
                            decode_blank_label(token, LabelAlphabet::BlankNodeLabel);
                        if let Some(fresh) = blanks.get(&(label.into_owned(), scope)) {
                            Some(format!(
                                "_:{}",
                                encode_blank_label(
                                    fresh,
                                    BlankScope::DEFAULT,
                                    LabelAlphabet::BlankNodeLabel
                                )
                            ))
                        } else {
                            failure = Some(missing());
                            None
                        }
                    },
                );
                if let Some(error) = failure {
                    return Err(error);
                }
                let lexical = match rewritten {
                    std::borrow::Cow::Borrowed(_) => lexical_form,
                    std::borrow::Cow::Owned(rewritten) => rewritten,
                };
                Ok(TermValue::Literal {
                    lexical_form: lexical,
                    datatype,
                    language,
                    direction,
                })
            }
            other => Ok(other),
        },
        |s, p, o| {
            Ok(TermValue::Triple {
                s: s.into(),
                p: p.into(),
                o: o.into(),
            })
        },
    )
}

/// The destination graph VALUE of a graph target (`Default` → `None`, `Named` → the
/// IRI value). Only `Default`/`Named` are valid as a re-key destination (LOAD's
/// destination and ADD/MOVE/COPY operands are `GraphOrDefault`); a `NamedGraphs`/`All`
/// target is meaningless as a single destination — the parser never produces it in
/// these positions, so reaching it is a hard error (no silent coercion to default).
fn graph_target_value(target: &GraphTarget) -> Result<Option<TermValue>, RdfDiagnostic> {
    match target {
        GraphTarget::Default => Ok(None),
        GraphTarget::Named(n) => Ok(Some(named_node_to_value(n))),
        GraphTarget::NamedGraphs | GraphTarget::All => Err(RdfDiagnostic::error(
            "native-sparql-update-bad-destination",
            "an ADD/MOVE/COPY/LOAD destination must be DEFAULT or a single named GRAPH, \
             not NAMED or ALL",
        )),
    }
}

/// Every effective quad of a graph target, as owned value-quads.
///
/// `Default` → the default graph; `Named(g)` → that one named graph; `NamedGraphs`
/// → all named graphs (every quad whose graph slot is `Some`); `All` → every quad.
fn quads_of_target(target: &GraphTarget, m: &MutableDataset) -> Vec<QuadValues> {
    match target {
        GraphTarget::Default => m.quads_for_pattern(None, None, None, GraphMatchValue::Default),
        GraphTarget::Named(n) => {
            let g = named_node_to_value(n);
            m.quads_for_pattern(None, None, None, GraphMatchValue::Named(&g))
        }
        GraphTarget::All => m.quads_for_pattern(None, None, None, GraphMatchValue::Any),
        GraphTarget::NamedGraphs => m
            .quads_for_pattern(None, None, None, GraphMatchValue::Any)
            .into_iter()
            .filter(|q| q.g.is_some())
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use purrdf_core::{RdfDatasetBuilder, RdfLiteral};
    use purrdf_sparql_algebra::SparqlParser;

    #[test]
    fn load_counter_admits_complete_batches_or_refuses_before_minting() {
        let make = |with_blank| RecordValues {
            kind: purrdf_core::RecordKind::Ordinary,
            quad: QuadValues {
                s: if with_blank {
                    TermValue::blank("b")
                } else {
                    TermValue::iri("https://example.org/s")
                },
                p: TermValue::iri("https://example.org/p"),
                o: TermValue::simple_literal("opaque _:b"),
                g: Some(TermValue::blank("discarded")),
            },
        };
        let mut full = u64::MAX;
        let records = fresh_load_records(vec![make(false)], None, &mut full, None).unwrap();
        assert_eq!(full, u64::MAX);
        assert_eq!(records[0].quad.g, None);
        assert_eq!(records[0].quad.o, TermValue::simple_literal("opaque _:b"));
        let error = fresh_load_records(vec![make(true)], None, &mut full, None).unwrap_err();
        assert_eq!(error.code, "native-sparql-load-blank-capacity");
        assert_eq!(full, u64::MAX);
        let mut available = u64::MAX - 1;
        let records = fresh_load_records(
            vec![make(true), make(true)],
            None,
            &mut available,
            Some("prefix_"),
        )
        .unwrap();
        assert_eq!(available, u64::MAX);
        assert_eq!(
            records[0].quad.s, records[1].quad.s,
            "one original pair consumes one identity"
        );
        assert_eq!(
            records[0].quad.s,
            TermValue::blank(format!("prefix_c{}", u64::MAX))
        );
        let mut insufficient = u64::MAX - 1;
        let mut different = make(true);
        different.quad.s = TermValue::Blank {
            label: "b".to_owned(),
            scope: BlankScope(1),
        };
        assert_eq!(
            fresh_load_records(vec![make(true), different], None, &mut insufficient, None)
                .unwrap_err()
                .code,
            "native-sparql-load-blank-capacity"
        );
        assert_eq!(insufficient, u64::MAX - 1);
    }

    #[test]
    fn load_map_invariant_refuses_bare_and_composite_missing_identities() {
        let blanks = DetHashMap::default();
        for term in [
            TermValue::blank("missing"),
            TermValue::Literal {
                lexical_form: "[_:missing]".to_owned(),
                datatype: "http://w3id.org/awslabs/neptune/SPARQL-CDTs/List".to_owned(),
                language: None,
                direction: None,
            },
        ] {
            assert_eq!(
                fresh_load_term(term, &blanks).unwrap_err().code,
                "native-sparql-load-blank-map"
            );
        }
        assert_eq!(
            fresh_load_term(TermValue::simple_literal("_:missing"), &blanks).unwrap(),
            TermValue::simple_literal("_:missing")
        );
    }

    const EX: &str = "http://example.org/";

    fn iri(local: &str) -> TermValue {
        TermValue::Iri(format!("{EX}{local}"))
    }

    fn parse(text: &str) -> Update {
        SparqlParser::new()
            .parse_update(&format!("PREFIX ex: <{EX}>\n{text}"))
            .expect("update parses")
    }

    /// A fresh mutable dataset over the given default-graph (s,p,o) IRI triples.
    fn mut_with(triples: &[(&str, &str, &str)]) -> MutableDataset {
        let mut b = RdfDatasetBuilder::new();
        for (s, p, o) in triples {
            let s = b.intern_iri(&format!("{EX}{s}")).unwrap();
            let p = b.intern_iri(&format!("{EX}{p}")).unwrap();
            let o = b.intern_iri(&format!("{EX}{o}")).unwrap();
            b.push_quad(s, p, o, None).unwrap();
        }
        MutableDataset::new(b.freeze().expect("freeze base"))
    }

    /// A fresh mutable dataset over `n` distinct `ex:knows` edges
    /// (`ex:s{i} ex:knows ex:o{i}`), so a `WHERE { ?s ex:knows ?o }` matches
    /// exactly `n` rows, each with a distinct subject/object pair.
    fn mut_with_knows_n(n: usize) -> MutableDataset {
        let mut b = RdfDatasetBuilder::new();
        let knows = b.intern_iri(&format!("{EX}knows")).unwrap();
        for i in 0..n {
            let s = b.intern_iri(&format!("{EX}s{i}")).unwrap();
            let o = b.intern_iri(&format!("{EX}o{i}")).unwrap();
            b.push_quad(s, knows, o, None).unwrap();
        }
        MutableDataset::new(b.freeze().expect("freeze base"))
    }

    /// The effective quads as a comparable set of value tuples.
    fn quad_set(m: &MutableDataset) -> std::collections::BTreeSet<String> {
        m.quads_for_pattern(None, None, None, GraphMatchValue::Any)
            .iter()
            .map(|q| format!("{:?}|{:?}|{:?}|{:?}", q.s, q.p, q.o, q.g))
            .collect()
    }

    /// The ungoverned WHERE-evaluation config every test in this module runs under: the
    /// governed surface is exercised from the public API (`tests/governed_update.rs`),
    /// because that is the only vantage a consumer has on it.
    fn ungoverned(order_cache: &BoundedOrderCache) -> UpdateEvalConfig<'_> {
        UpdateEvalConfig {
            xpath_regex: None,
            standpoint_predicates: None,
            order_cache,
            governors: None,
            options: QueryOptions::EMPTY,
        }
    }

    /// The diagnostic code of a failed request.
    ///
    /// A governor trip has no code — it is a [`TrippedGovernor`], not a diagnostic — so
    /// reaching that arm from an ungoverned request is itself the failure.
    fn failure_code(abort: UpdateAbort) -> String {
        match abort {
            UpdateAbort::Failed(diagnostic) => diagnostic.code,
            UpdateAbort::Tripped(tripped) => panic!(
                "an ungoverned request cannot trip, yet it reported {}",
                tripped.label()
            ),
        }
    }

    fn run(text: &str, m: &mut MutableDataset) {
        let cache = BoundedOrderCache::default();
        let cfg = ungoverned(&cache);
        eval_update(&parse(text), m, None, &cfg, None).expect("update applies");
    }

    #[test]
    fn remembered_create_registers_an_empty_graph() {
        let base = mut_with(&[]).freeze().expect("empty base");
        let mut mutable =
            MutableDataset::new_with_graph_existence(base, GraphExistenceMode::RememberEmpty);
        run("CREATE GRAPH ex:new", &mut mutable);
        assert!(mutable.has_named_graph(&iri("new")));
    }

    #[test]
    fn insert_data_adds_quad() {
        let mut m = mut_with(&[]);
        run("INSERT DATA { ex:a ex:p ex:b }", &mut m);
        let frozen = m.freeze().expect("freeze");
        assert_eq!(frozen.quad_count(), 1);
        assert!(frozen.term_id_by_value(&iri("a")).is_some());
    }

    #[test]
    fn late_raw_values_preserve_fresh_bnode_identity_in_update_where() {
        use purrdf_sparql_algebra::{BlankNode, GraphPattern, GroundTerm, Variable};

        for prefix in [None, Some("caller_")] {
            for (comparison, expected) in [("=", 0), ("!=", 1)] {
                let mut update = parse(&format!(
                    "INSERT {{ ex:fresh ex:p ex:o }} WHERE {{ BIND(BNODE() AS ?fresh) \
                     FILTER(?fresh {comparison} ?existing) }}"
                ));
                let GraphUpdateOperation::DeleteInsert { pattern, .. } = &mut update.operations[0]
                else {
                    panic!("INSERT WHERE operation");
                };
                let GraphPattern::Filter { inner, .. } = &mut **pattern else {
                    panic!("FILTER body");
                };
                *inner = GraphPattern::Join {
                    left: inner.clone(),
                    right: GraphPattern::Values {
                        variables: vec![Variable::new("existing")],
                        bindings: vec![vec![Some(GroundTerm::BlankNode(BlankNode::new(format!(
                            "{}bnode1",
                            prefix.unwrap_or_default()
                        ))))]],
                    }
                    .into(),
                }
                .into();
                let mut target = mut_with(&[]);
                let cache = BoundedOrderCache::default();
                let mut config = ungoverned(&cache);
                config.options = config.options.with_bnode_mint_prefix(prefix);
                eval_update(&update, &mut target, None, &config, None)
                    .expect("raw late VALUES UPDATE");
                assert_eq!(
                    quad_set(&target).len(),
                    expected,
                    "fresh allocation is distinct from the later concrete input"
                );
            }
        }
    }

    /// Regression guard for the UPDATE side (`crate::construct` carries
    /// the `CONSTRUCT` twin): `instantiate_quad_with_default` must resolve its
    /// template's column ordinals ONCE per template — before the
    /// `for row in &seq.rows` loop in `delete_insert` — never once per (row,
    /// position) pair. `VarSchema::index_of` is `O(columns)` below
    /// `INDEXED_ABOVE`, so a per-row caller would make the mutation's per-row cost
    /// scale with row count. Running the SAME two-variable INSERT template over
    /// two different `WHERE`-matched row counts and asserting the `index_of` call
    /// delta is IDENTICAL both times fails loudly if a future edit reintroduces
    /// `index_of` into the row loop.
    #[test]
    fn index_of_is_not_called_per_update_row() {
        let update_text = "INSERT { ?s ex:related ?o } WHERE { ?s ex:knows ?o }";

        let mut small = mut_with_knows_n(3);
        VarSchema::reset_index_of_calls();
        run(update_text, &mut small);
        let small_calls = VarSchema::index_of_call_count();
        assert_eq!(
            quads_of_target(&GraphTarget::Default, &small)
                .iter()
                .filter(|q| q.p == iri("related"))
                .count(),
            3
        );

        let mut large = mut_with_knows_n(300);
        VarSchema::reset_index_of_calls();
        run(update_text, &mut large);
        let large_calls = VarSchema::index_of_call_count();
        assert_eq!(
            quads_of_target(&GraphTarget::Default, &large)
                .iter()
                .filter(|q| q.p == iri("related"))
                .count(),
            300
        );

        assert_eq!(
            small_calls, large_calls,
            "index_of call count must be independent of solution-row count \
             (3 rows: {small_calls} calls, 300 rows: {large_calls} calls) — a \
             per-row caller of index_of has come back, so the mutation's cost \
             now scales with the row count instead of staying constant per template"
        );
    }

    #[test]
    fn insert_data_blank_node_mints_a_blank() {
        let mut m = mut_with(&[]);
        run("INSERT DATA { _:x ex:p ex:b . _:x ex:q ex:c }", &mut m);
        let frozen = m.freeze().expect("freeze");
        // Two quads, sharing ONE minted blank subject (co-reference within the op).
        assert_eq!(frozen.quad_count(), 2);
        let mut blanks = std::collections::BTreeSet::new();
        for q in frozen.quads() {
            if let purrdf_core::TermRef::Blank { label, .. } = frozen.resolve(q.s) {
                blanks.insert(label.to_owned());
            }
        }
        assert_eq!(blanks.len(), 1, "the two quads share one minted blank");
    }

    #[test]
    fn delete_data_removes_quad() {
        let mut m = mut_with(&[("a", "p", "b"), ("a", "p", "c")]);
        run("DELETE DATA { ex:a ex:p ex:b }", &mut m);
        let set = quad_set(&m);
        assert_eq!(set.len(), 1);
        assert!(!m.contains(&QuadValues::triple(iri("a"), iri("p"), iri("b"))));
        assert!(m.contains(&QuadValues::triple(iri("a"), iri("p"), iri("c"))));
    }

    #[test]
    fn delete_where_removes_matches() {
        let mut m = mut_with(&[("a", "p", "b"), ("a", "p", "c"), ("a", "q", "d")]);
        run("DELETE WHERE { ?s ex:p ?o }", &mut m);
        // Only the two ex:p quads go; the ex:q quad survives.
        assert_eq!(quad_set(&m).len(), 1);
        assert!(m.contains(&QuadValues::triple(iri("a"), iri("q"), iri("d"))));
    }

    #[test]
    fn delete_insert_modify_round_trips_a_where_bound_value() {
        // The inserted quad's OBJECT is a WHERE-bound value (?o). It must survive the
        // snapshot → mutable round-trip (value-space resolution).
        let mut m = mut_with(&[("a", "p", "b")]);
        run(
            "DELETE { ?s ex:p ?o } INSERT { ?s ex:q ?o } WHERE { ?s ex:p ?o }",
            &mut m,
        );
        // (a,p,b) gone, (a,q,b) present — and b is the WHERE-bound object value.
        assert!(!m.contains(&QuadValues::triple(iri("a"), iri("p"), iri("b"))));
        assert!(m.contains(&QuadValues::triple(iri("a"), iri("q"), iri("b"))));
    }

    #[test]
    fn insert_only_modify_keeps_source() {
        let mut m = mut_with(&[("a", "p", "b")]);
        run("INSERT { ?s ex:q ?o } WHERE { ?s ex:p ?o }", &mut m);
        assert!(m.contains(&QuadValues::triple(iri("a"), iri("p"), iri("b"))));
        assert!(m.contains(&QuadValues::triple(iri("a"), iri("q"), iri("b"))));
    }

    // ── SPARQL §16.2 positional validity, on the UPDATE path ─────────────────
    //
    // `DELETE`/`INSERT` templates and the variable-free `DATA` path share ONE
    // ill-formedness gate with `CONSTRUCT`, and an instantiation that fails it
    // is SKIPPED, not errored. The rule is graded here on every kind of term an
    // asserted position refuses, because the CONSTRUCT-side tests cannot see the
    // UPDATE sinks: a template quad that slips past the gate reaches
    // `MutableDataset::freeze`, where it is a hard error that aborts the whole
    // request rather than dropping one statement.

    /// A base carrying ONE RDF 1.2 reifier declaration,
    /// `ex:r rdf:reifies <<( ex:a ex:p ex:b )>>` — the ordinary shape that puts a
    /// TRIPLE TERM in reach of a plain triple pattern.
    fn mut_with_a_triple_term() -> MutableDataset {
        let mut b = RdfDatasetBuilder::new();
        let a = b.intern_iri(&format!("{EX}a")).unwrap();
        let p = b.intern_iri(&format!("{EX}p")).unwrap();
        let o = b.intern_iri(&format!("{EX}b")).unwrap();
        let r = b.intern_iri(&format!("{EX}r")).unwrap();
        let quoted = b.intern_triple(a, p, o).unwrap();
        b.push_reifier(r, quoted).unwrap();
        MutableDataset::new(b.freeze().expect("freeze base"))
    }

    /// A base holding the single triple `ex:a ex:p "hello"`.
    fn mut_with_a_literal() -> MutableDataset {
        let mut b = RdfDatasetBuilder::new();
        let a = b.intern_iri(&format!("{EX}a")).unwrap();
        let p = b.intern_iri(&format!("{EX}p")).unwrap();
        let lit = b.intern_literal(RdfLiteral::simple("hello")).unwrap();
        b.push_quad(a, p, lit, None).unwrap();
        MutableDataset::new(b.freeze().expect("freeze base"))
    }

    const REIFIES_IRI: &str = "<http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies>";

    #[test]
    fn insert_template_skips_a_literal_subject_and_keeps_its_sibling() {
        let mut m = mut_with_a_literal();
        run(
            "INSERT { ?s ex:q ?o . ?o ex:q ?s } WHERE { ?s ex:p ?o }",
            &mut m,
        );
        // The first template triple lands; the second puts the literal `?o` in
        // subject position and is dropped.
        assert!(m.contains(&QuadValues::triple(
            iri("a"),
            iri("q"),
            TermValue::simple_literal("hello"),
        )));
        assert_eq!(quad_set(&m).len(), 2, "the base quad plus the kept insert");
        m.freeze()
            .expect("a skipped instantiation is never interned");
    }

    #[test]
    fn insert_template_skips_a_triple_term_subject_and_keeps_its_sibling() {
        let mut m = mut_with_a_triple_term();
        let before = quad_set(&m).len();
        run(
            &format!("INSERT {{ ?r ex:q ?t . ?t ex:q ?r }} WHERE {{ ?r {REIFIES_IRI} ?t }}"),
            &mut m,
        );
        // `?r ex:q ?t` is well-formed — a triple term is a legal OBJECT — so a
        // dataset that merely stayed put would not prove the skip fired.
        assert_eq!(
            quad_set(&m).len(),
            before + 1,
            "exactly the well-formed template triple lands"
        );
        m.freeze()
            .expect("a triple term in subject position is skipped, never interned");
    }

    #[test]
    fn insert_template_skips_an_ill_formed_object_triple_term() {
        // A triple term is a legal object, but its own components still carry the
        // term model: `<<( "hello" ex:p ?s )>>` has a literal subject.
        let mut m = mut_with_a_literal();
        run(
            "INSERT { ?s ex:q <<( ?o ex:p ?s )>> } WHERE { ?s ex:p ?o }",
            &mut m,
        );
        assert_eq!(quad_set(&m).len(), 1, "only the base quad remains");
        m.freeze()
            .expect("an ill-formed object triple term is skipped, never interned");
    }

    #[test]
    fn insert_template_skips_a_nested_triple_term_subject() {
        // The OTHER half of the triple-term-component rule, and the one an
        // INSERT makes PERSISTENT. RDF 1.2 nests a triple term in exactly one
        // position — the OBJECT of another triple term — so `<<( ?t ex:q ?r )>>`
        // with `?t` bound to a triple term is ill-formed, and `?t` is bound
        // straight from the reifier declaration any RDF 1.2 input carries.
        //
        // Unlike the literal half, nothing downstream refuses this: it interned,
        // it froze, and it was written out as a document PurRDF's own readers
        // then rejected. So the assertion is a COUNT, not merely a successful
        // freeze — the well-formed sibling proves the WHERE matched, and the
        // absent second quad proves the skip fired rather than the row missing.
        let mut m = mut_with_a_triple_term();
        let before = quad_set(&m).len();
        run(
            &format!(
                "INSERT {{ ?r ex:q ?t . ?r ex:q <<( ?t ex:q ?r )>> }} \
                 WHERE {{ ?r {REIFIES_IRI} ?t }}"
            ),
            &mut m,
        );
        assert_eq!(
            quad_set(&m).len(),
            before + 1,
            "exactly the well-formed template triple lands"
        );
        for q in m.quads_for_pattern(None, None, None, GraphMatchValue::Any) {
            assert!(
                object_term_model_holds(&q.o),
                "a persisted object breaks the RDF 1.2 term model: {:?}",
                q.o
            );
        }
        m.freeze()
            .expect("a nested triple-term subject is skipped, never interned");
    }

    /// The RDF 1.2 term model on an OBJECT: any term, and when it is a triple
    /// term, an IRI-or-blank subject, an IRI predicate, and the same rule again
    /// on its object. Spelled out here rather than reusing the evaluator's own
    /// predicate on purpose — a test that called the code under test would agree
    /// with it by construction.
    fn object_term_model_holds(v: &TermValue) -> bool {
        match v {
            TermValue::Triple { s, p, o } => {
                matches!(**s, TermValue::Iri(_) | TermValue::Blank { .. })
                    && matches!(**p, TermValue::Iri(_))
                    && object_term_model_holds(o)
            }
            _ => true,
        }
    }

    /// The DELETE sink is a set removal, so it cannot *itself* reject an
    /// ill-formed quad — no dataset can hold one — and this case is therefore
    /// weaker than its INSERT twin by nature: it pins that the removal path
    /// stays a no-op and never becomes an error, rather than proving the gate
    /// fires. It is kept because DELETE and INSERT share the gate, so a future
    /// change that made ill-formedness fatal would show up here first.
    #[test]
    fn delete_template_with_a_triple_term_subject_removes_nothing_and_errors_on_nothing() {
        let mut m = mut_with_a_triple_term();
        let before = quad_set(&m);
        run(
            &format!("DELETE {{ ?t ex:q ?r }} WHERE {{ ?r {REIFIES_IRI} ?t }}"),
            &mut m,
        );
        assert_eq!(quad_set(&m), before);
    }

    #[test]
    fn insert_data_skips_an_ill_formed_ground_quad() {
        // The variable-free path runs the same gate, so a ground spelling the
        // parser admits but the term model refuses is dropped rather than
        // aborting the operation — exactly as a ground literal subject already is.
        let mut m = mut_with(&[]);
        run(
            "INSERT DATA { <<( ex:a ex:p ex:b )>> ex:q ex:c . \
             ex:d ex:q <<( \"hello\" ex:p ex:b )>> . \
             ex:a ex:q ex:c }",
            &mut m,
        );
        assert_eq!(
            quad_set(&m).len(),
            1,
            "only the well-formed ground quad is inserted"
        );
        assert!(m.contains(&QuadValues::triple(iri("a"), iri("q"), iri("c"))));
        m.freeze()
            .expect("the ill-formed ground quads were skipped, never interned");
    }

    #[test]
    fn clear_default_empties_default_graph() {
        let mut m = mut_with(&[("a", "p", "b"), ("a", "p", "c")]);
        run("CLEAR DEFAULT", &mut m);
        assert!(quad_set(&m).is_empty());
    }

    #[test]
    fn drop_named_graph_removes_its_quads() {
        // A base with a default-graph quad and a named-graph quad.
        let mut b = RdfDatasetBuilder::new();
        let s = b.intern_iri(&format!("{EX}a")).unwrap();
        let p = b.intern_iri(&format!("{EX}p")).unwrap();
        let o = b.intern_iri(&format!("{EX}b")).unwrap();
        let g = b.intern_iri(&format!("{EX}g")).unwrap();
        b.push_quad(s, p, o, None).unwrap();
        b.push_quad(s, p, o, Some(g)).unwrap();
        let mut m = MutableDataset::new(b.freeze().expect("freeze"));

        run("DROP GRAPH ex:g", &mut m);
        // The named-graph quad is gone; the default-graph quad survives.
        let remaining = m.quads_for_pattern(None, None, None, GraphMatchValue::Any);
        assert_eq!(remaining.len(), 1);
        assert!(remaining[0].g.is_none());
    }

    #[test]
    fn create_graph_is_a_noop() {
        let mut m = mut_with(&[("a", "p", "b")]);
        run("CREATE GRAPH ex:g", &mut m);
        // No change — graph existence is implicit.
        assert_eq!(quad_set(&m).len(), 1);
    }

    #[test]
    fn add_copies_source_into_dest_keeping_both() {
        // ADD default TO GRAPH ex:g — default-graph quads are copied into ex:g and
        // the default graph is untouched.
        let mut m = mut_with(&[("a", "p", "b")]);
        run("ADD DEFAULT TO GRAPH ex:g", &mut m);
        let all = m.quads_for_pattern(None, None, None, GraphMatchValue::Any);
        assert_eq!(all.len(), 2, "default kept + named copy added");
        assert_eq!(all.iter().filter(|q| q.g.is_none()).count(), 1);
        assert_eq!(all.iter().filter(|q| q.g == Some(iri("g"))).count(), 1);
    }

    #[test]
    fn move_clears_source_after_copy() {
        let mut m = mut_with(&[("a", "p", "b")]);
        run("MOVE DEFAULT TO GRAPH ex:g", &mut m);
        let all = m.quads_for_pattern(None, None, None, GraphMatchValue::Any);
        assert_eq!(all.len(), 1, "source emptied, dest has the one quad");
        assert_eq!(all[0].g, Some(iri("g")));
    }

    #[test]
    fn copy_replaces_dest_then_fills_it() {
        // Seed ex:g with a stale quad; COPY default → ex:g must clear ex:g first.
        let mut b = RdfDatasetBuilder::new();
        let s = b.intern_iri(&format!("{EX}a")).unwrap();
        let p = b.intern_iri(&format!("{EX}p")).unwrap();
        let o = b.intern_iri(&format!("{EX}b")).unwrap();
        let stale = b.intern_iri(&format!("{EX}stale")).unwrap();
        let g = b.intern_iri(&format!("{EX}g")).unwrap();
        b.push_quad(s, p, o, None).unwrap(); // default (a,p,b)
        b.push_quad(stale, p, o, Some(g)).unwrap(); // ex:g (stale,p,b)
        let mut m = MutableDataset::new(b.freeze().expect("freeze"));

        run("COPY DEFAULT TO GRAPH ex:g", &mut m);
        let in_g: Vec<_> = m
            .quads_for_pattern(None, None, None, GraphMatchValue::Named(&iri("g")))
            .into_iter()
            .collect();
        assert_eq!(in_g.len(), 1, "dest cleared then filled from source");
        assert_eq!(in_g[0].s, iri("a"), "stale quad gone, source quad present");
    }

    #[test]
    fn move_self_to_self_preserves_the_graph() {
        // MOVE GRAPH ex:g TO GRAPH ex:g is a no-op (SPARQL 1.1 Update §3.2.4). Without the
        // same-graph guard the suppression-delta double-remove would empty ex:g.
        let mut b = RdfDatasetBuilder::new();
        let s = b.intern_iri(&format!("{EX}a")).unwrap();
        let p = b.intern_iri(&format!("{EX}p")).unwrap();
        let o = b.intern_iri(&format!("{EX}b")).unwrap();
        let g = b.intern_iri(&format!("{EX}g")).unwrap();
        b.push_quad(s, p, o, Some(g)).unwrap();
        let mut m = MutableDataset::new(b.freeze().expect("freeze"));

        run("MOVE GRAPH ex:g TO GRAPH ex:g", &mut m);
        let in_g = m.quads_for_pattern(None, None, None, GraphMatchValue::Named(&iri("g")));
        assert_eq!(in_g.len(), 1, "self-MOVE preserves the graph's quad");
        assert_eq!(in_g[0].s, iri("a"));

        // The same guard makes self-COPY and self-ADD no-ops too.
        run("COPY GRAPH ex:g TO GRAPH ex:g", &mut m);
        run("ADD GRAPH ex:g TO GRAPH ex:g", &mut m);
        let still = m.quads_for_pattern(None, None, None, GraphMatchValue::Named(&iri("g")));
        assert_eq!(still.len(), 1, "self COPY/ADD leave the graph unchanged");
    }

    #[test]
    fn graph_op_to_named_or_all_destination_is_a_hard_error() {
        // The parser only ever produces DEFAULT/GRAPH destinations, but if a NAMED/ALL
        // destination ever reaches a single-graph re-key it is a hard error, not a
        // silent coercion to the default graph.
        let mut m = mut_with(&[("a", "p", "b")]);
        let upd = Update {
            operations: vec![GraphUpdateOperation::Move {
                silent: false,
                source: GraphTarget::Default,
                destination: GraphTarget::All,
            }],
            base_iri: None,
            version: None,
        };
        let cache = BoundedOrderCache::default();
        let cfg = ungoverned(&cache);
        let code = failure_code(eval_update(&upd, &mut m, None, &cfg, None).unwrap_err());
        assert_eq!(code, "native-sparql-update-bad-destination");
        // The base is untouched (the error aborts before any mutation lands here, and
        // the engine seam's branch/freeze guarantees atomicity at the request level).
        assert_eq!(quad_set(&m).len(), 1);
    }

    // ── VERSION admission ───────────────────────────────────────────────────

    #[test]
    fn unrecognized_version_refused_and_leaves_dataset_unchanged() {
        let mut m = mut_with(&[("a", "p", "b")]);
        let before = quad_set(&m);
        let cache = BoundedOrderCache::default();
        let cfg = ungoverned(&cache);
        let code = failure_code(
            eval_update(
                &parse("VERSION \"9.9\" INSERT DATA { ex:x ex:y ex:z }"),
                &mut m,
                None,
                &cfg,
                None,
            )
            .unwrap_err(),
        );
        assert_eq!(code, "native-sparql-unsupported");
        // The chokepoint runs before the blank-mint counter is even initialized, let
        // alone before any operation applies — the store must be exactly what it was.
        assert_eq!(quad_set(&m), before, "no mutation applied");
    }

    #[test]
    fn recognized_versions_still_apply() {
        for version in ["1.2", "1.2-basic"] {
            let mut m = mut_with(&[]);
            let cache = BoundedOrderCache::default();
            let cfg = ungoverned(&cache);
            eval_update(
                &parse(&format!(
                    "VERSION \"{version}\" INSERT DATA {{ ex:x ex:y ex:z }}"
                )),
                &mut m,
                None,
                &cfg,
                None,
            )
            .unwrap_or_else(|_| panic!("VERSION {version:?} must apply"));
            assert_eq!(quad_set(&m).len(), 1);
        }
    }

    #[test]
    fn basic_profile_gate_refuses_triple_term_and_leaves_dataset_unchanged() {
        let mut m = mut_with(&[("a", "p", "b")]);
        let before = quad_set(&m);
        let cache = BoundedOrderCache::default();
        let cfg = ungoverned(&cache);
        let code = failure_code(
            eval_update(
                &parse(
                    "VERSION \"1.2-basic\" INSERT DATA { ex:x ex:reifies <<( ex:a ex:p ex:b )>> }",
                ),
                &mut m,
                None,
                &cfg,
                None,
            )
            .unwrap_err(),
        );
        assert_eq!(code, "native-sparql-unsupported");
        // Same admission chokepoint as the unrecognized-VERSION case: it runs before any
        // operation applies, so the store is exactly what it was.
        assert_eq!(quad_set(&m), before, "no mutation applied");
    }

    #[test]
    fn basic_profile_gate_admits_a_within_profile_update() {
        let mut m = mut_with(&[]);
        let cache = BoundedOrderCache::default();
        let cfg = ungoverned(&cache);
        eval_update(
            &parse("VERSION \"1.2-basic\" INSERT DATA { ex:x ex:y ex:z }"),
            &mut m,
            None,
            &cfg,
            None,
        )
        .expect("a within-profile update must still apply");
        assert_eq!(quad_set(&m).len(), 1);
    }

    // ── LOAD ─────────────────────────────────────────────────────────────────

    struct TestResolver {
        ds: Arc<RdfDataset>,
    }
    impl GraphResolver for TestResolver {
        fn resolve(&self, _request: GraphResolveRequest<'_>) -> Result<Arc<RdfDataset>, LoadError> {
            Ok(self.ds.clone())
        }
    }

    fn loadable() -> Arc<RdfDataset> {
        let mut b = RdfDatasetBuilder::new();
        let s = b.intern_iri(&format!("{EX}loaded")).unwrap();
        let p = b.intern_iri(&format!("{EX}p")).unwrap();
        let o = b.intern_literal(RdfLiteral::simple("v")).unwrap();
        b.push_quad(s, p, o, None).unwrap();
        b.freeze().expect("freeze loadable")
    }

    #[test]
    fn load_with_resolver_imports_into_default_graph() {
        let mut m = mut_with(&[]);
        let resolver = TestResolver { ds: loadable() };
        let cache = BoundedOrderCache::default();
        let cfg = ungoverned(&cache);
        eval_update(&parse("LOAD ex:doc"), &mut m, Some(&resolver), &cfg, None).expect("load");
        let frozen = m.freeze().expect("freeze");
        assert_eq!(frozen.quad_count(), 1);
        assert!(frozen.term_id_by_value(&iri("loaded")).is_some());
    }

    #[test]
    fn load_into_named_graph_rekeys_to_destination() {
        let mut m = mut_with(&[]);
        let resolver = TestResolver { ds: loadable() };
        let cache = BoundedOrderCache::default();
        let cfg = ungoverned(&cache);
        eval_update(
            &parse("LOAD ex:doc INTO GRAPH ex:g"),
            &mut m,
            Some(&resolver),
            &cfg,
            None,
        )
        .expect("load into");
        let all = m.quads_for_pattern(None, None, None, GraphMatchValue::Any);
        assert_eq!(all.len(), 1);
        assert_eq!(
            all[0].g,
            Some(iri("g")),
            "re-keyed to the destination graph"
        );
    }

    #[test]
    fn load_without_resolver_is_a_hard_error() {
        use purrdf_testkit::error_capture::Capture;
        use thin_rust_error::ErrorValue;

        let mut m = mut_with(&[]);
        let cache = BoundedOrderCache::default();
        let cfg = ungoverned(&cache);
        let Err(UpdateAbort::Failed(diagnostic)) =
            eval_update(&parse("LOAD ex:doc"), &mut m, None, &cfg, None)
        else {
            panic!("missing resolver must produce a diagnostic");
        };
        assert_eq!(diagnostic.code, "native-sparql-load-no-resolver");
        let cause = Capture::read(diagnostic.native_cause().expect("missing resolver cause"));
        assert_eq!(cause.code, "load-resolver-missing");
        assert!(
            matches!(cause.field("source"), ErrorValue::Identifier(iri) if iri == format!("{EX}doc"))
        );
    }

    #[test]
    fn load_silent_without_resolver_is_a_noop_ok() {
        let mut m = mut_with(&[("a", "p", "b")]);
        let cache = BoundedOrderCache::default();
        let cfg = ungoverned(&cache);
        eval_update(&parse("LOAD SILENT ex:doc"), &mut m, None, &cfg, None)
            .expect("silent load no-ops");
        assert_eq!(quad_set(&m).len(), 1, "unchanged");
    }

    /// A resolver that fails every source with the error `failure` builds.
    struct FailingResolver(fn() -> LoadError);
    impl GraphResolver for FailingResolver {
        fn resolve(&self, _request: GraphResolveRequest<'_>) -> Result<Arc<RdfDataset>, LoadError> {
            Err((self.0)())
        }
    }

    /// A resolver failure's constructor, beside the kind `LOAD SILENT` records it as.
    type LoadFailure = (fn() -> LoadError, &'static str);

    /// Every failure a resolver can report, beside the kind `LOAD SILENT` records it as.
    fn load_failures() -> [LoadFailure; 5] {
        [
            (
                || LoadError::Transport("unreachable".to_owned()),
                "transport",
            ),
            (|| LoadError::Decode("not Turtle".to_owned()), "decode"),
            (
                || {
                    LoadError::Denied(crate::service::ServiceDenial::new(
                        format!("{EX}doc"),
                        crate::service::ServiceCapability::Network,
                        "no network for it",
                    ))
                },
                "denied",
            ),
            (
                || LoadError::HostDenied("blocked".to_owned()),
                "host-denied",
            ),
            (|| LoadError::Fault("no answer".to_owned()), "fault"),
        ]
    }

    /// The outcome of a `LOAD`, the store's size after it, and its silenced evidence.
    type LoadRun = (
        Result<(), UpdateAbort>,
        usize,
        purrdf_core::SilencedEvidence,
    );

    /// Apply `update` governed (metered) over `(a, p, b)`.
    fn load_governed(update: &str, resolver: Option<&dyn GraphResolver>) -> LoadRun {
        let mut m = mut_with(&[("a", "p", "b")]);
        let cache = BoundedOrderCache::default();
        let state = Arc::new(GovernorState::new(
            &crate::governor::QueryGovernors::METERED,
        ));
        let cfg = UpdateEvalConfig {
            xpath_regex: None,
            standpoint_predicates: None,
            order_cache: &cache,
            governors: Some(&state),
            options: QueryOptions::EMPTY,
        };
        let outcome = eval_update(&parse(update), &mut m, resolver, &cfg, None);
        let silenced = state.evidence().silenced;
        (outcome, quad_set(&m).len(), silenced)
    }

    fn silenced_load<'a>(
        records: &'a [purrdf_core::SilencedInvocation],
        kind: &str,
    ) -> &'a purrdf_core::SilencedInvocation {
        let [record] = records else {
            panic!("expected one silenced LOAD: {records:?}");
        };
        assert_eq!(record.target.label(), "load");
        assert_eq!(record.target.name(), format!("{EX}doc"));
        assert_eq!(record.kind.label(), kind);
        record
    }

    #[test]
    fn load_silent_succeeds_for_every_failure_and_records_it() {
        use purrdf_testkit::error_capture::Capture;
        use thin_rust_error::ErrorValue;

        for (failure, kind) in load_failures() {
            let resolver = FailingResolver(failure);
            let (outcome, quads, silenced) = load_governed("LOAD SILENT ex:doc", Some(&resolver));
            assert!(outcome.is_ok(), "{kind}: SILENT succeeds");
            assert_eq!(quads, 1, "{kind}: nothing loaded");
            let cause = silenced_load(&silenced, kind)
                .native_cause()
                .expect("original silenced refusal");
            assert_eq!(
                (cause as &dyn std::error::Error).downcast_ref::<LoadError>(),
                Some(&failure())
            );
            // Without SILENT: the failure, under its own code, and nothing recorded.
            let (outcome, _, silenced) = load_governed("LOAD ex:doc", Some(&resolver));
            match outcome {
                Err(UpdateAbort::Failed(diagnostic)) => {
                    let expected = failure();
                    assert_eq!(diagnostic.code, expected.code(), "{kind}");
                    assert!(diagnostic.message.starts_with(&format!("LOAD <{EX}doc>: ")));
                    let cause = diagnostic
                        .native_cause()
                        .expect("original resolver refusal");
                    assert_eq!(
                        (cause as &dyn std::error::Error).downcast_ref::<LoadError>(),
                        Some(&expected),
                        "{kind}"
                    );
                    if matches!(expected, LoadError::Denied(_)) {
                        let denial = Capture::read(cause).child("cause");
                        assert_eq!(denial.code, "service-denial");
                        assert!(matches!(
                            denial.field("endpoint"),
                            ErrorValue::Identifier(endpoint) if endpoint == format!("{EX}doc")
                        ));
                    }
                }
                other => panic!("{kind}: expected the failure, got {other:?}"),
            }
            assert!(silenced.is_empty(), "{kind}");
        }
        // No resolver at all: the same, recorded as unconfigured.
        let (outcome, quads, silenced) = load_governed("LOAD SILENT ex:doc", None);
        assert!(outcome.is_ok());
        assert_eq!(quads, 1);
        let missing = Capture::read(silenced_load(&silenced, "unconfigured")).child("cause");
        assert_eq!(missing.code, "load-resolver-missing");
        assert!(
            matches!(missing.field("source"), ErrorValue::Identifier(iri) if iri == format!("{EX}doc"))
        );
        let (outcome, _, _) = load_governed("LOAD ex:doc", None);
        assert!(
            matches!(&outcome, Err(UpdateAbort::Failed(d)) if d.code == "native-sparql-load-no-resolver"),
            "{outcome:?}"
        );
        // The neighbour: a resolver that answers loads its quad under SILENT too, and
        // records nothing.
        let resolver = TestResolver { ds: loadable() };
        let (outcome, quads, silenced) = load_governed("LOAD SILENT ex:doc", Some(&resolver));
        assert!(outcome.is_ok());
        assert_eq!(quads, 2, "the loaded quad beside the original");
        assert!(silenced.is_empty());
    }

    /// A storage refusal is operational: `LOAD SILENT` fails the request with the
    /// evaluation code, records nothing and leaves the store unchanged, and the error
    /// keeps its native cause. Its neighbour, a transport failure, is absorbed.
    #[test]
    fn load_silent_does_not_absorb_a_storage_refusal() {
        use purrdf_lex::allocation::StorageError;
        let document =
            FailingResolver(|| LoadError::Document(StorageError::AllocationFailed.into()));
        let (outcome, quads, silenced) = load_governed("LOAD SILENT ex:doc", Some(&document));
        assert!(
            matches!(outcome,Err(UpdateAbort::Failed(diagnostic)) if diagnostic.code=="native-sparql-evaluation")
        );
        assert_eq!(quads, 1);
        assert!(silenced.is_empty());
        let storage = FailingResolver(|| LoadError::Storage(StorageError::AllocationFailed));
        let (outcome, quads, silenced) = load_governed("LOAD SILENT ex:doc", Some(&storage));
        match outcome {
            Err(UpdateAbort::Failed(diagnostic)) => {
                assert_eq!(diagnostic.code, "native-sparql-evaluation");
                let load = diagnostic.native_cause().expect("original storage refusal");
                assert_eq!(
                    (load as &dyn std::error::Error).downcast_ref::<LoadError>(),
                    Some(&LoadError::Storage(StorageError::AllocationFailed))
                );
                let cause = std::error::Error::source(load)
                    .and_then(|cause| cause.downcast_ref::<StorageError>());
                assert_eq!(cause, Some(&StorageError::AllocationFailed));
            }
            other => panic!("expected the storage failure, got {other:?}"),
        }
        assert_eq!(quads, 1, "nothing loaded");
        assert!(silenced.is_empty());
        let transport = FailingResolver(|| LoadError::Transport("unreachable".to_owned()));
        let (outcome, quads, silenced) = load_governed("LOAD SILENT ex:doc", Some(&transport));
        assert!(outcome.is_ok(), "SILENT absorbs a transport failure");
        assert_eq!(quads, 1);
        silenced_load(&silenced, "transport");
    }

    #[test]
    fn a_host_reported_stop_is_the_trip_under_silent_too() {
        let resolver = FailingResolver(|| {
            LoadError::Governed(TrippedGovernor::Stopped {
                cause: purrdf_core::StopCause::Cancelled,
            })
        });
        for update in ["LOAD SILENT ex:doc", "LOAD ex:doc"] {
            let (outcome, quads, silenced) = load_governed(update, Some(&resolver));
            assert!(
                matches!(
                    outcome,
                    Err(UpdateAbort::Tripped(TrippedGovernor::Stopped { .. }))
                ),
                "{update}: {outcome:?}"
            );
            assert_eq!(quads, 1, "{update}");
            assert!(silenced.is_empty(), "{update}");
            let mut m = mut_with(&[("a", "p", "b")]);
            let cache = BoundedOrderCache::default();
            let cfg = ungoverned(&cache);
            let Err(UpdateAbort::Failed(diagnostic)) =
                eval_update(&parse(update), &mut m, Some(&resolver), &cfg, None)
            else {
                panic!("a resolver cannot trip an absent governor");
            };
            assert_eq!(diagnostic.code, "native-sparql-load-stopped");
            let cause = diagnostic.native_cause().expect("resolver-reported stop");
            assert_eq!(
                (cause as &dyn std::error::Error).downcast_ref::<LoadError>(),
                Some(&(resolver.0)())
            );
            assert_eq!(quad_set(&m).len(), 1);
        }
    }

    // ── USING ─────────────────────────────────────────────────────────────────

    /// A base with the same (a,p,b) triple in the default graph and in ex:g, plus a
    /// decoy (a,p,c) only in ex:g.
    fn base_default_and_named() -> MutableDataset {
        let mut b = RdfDatasetBuilder::new();
        let a = b.intern_iri(&format!("{EX}a")).unwrap();
        let p = b.intern_iri(&format!("{EX}p")).unwrap();
        let bb = b.intern_iri(&format!("{EX}b")).unwrap();
        let cc = b.intern_iri(&format!("{EX}c")).unwrap();
        let g = b.intern_iri(&format!("{EX}g")).unwrap();
        b.push_quad(a, p, bb, None).unwrap(); // default (a,p,b)
        b.push_quad(a, p, bb, Some(g)).unwrap(); // ex:g (a,p,b)
        b.push_quad(a, p, cc, Some(g)).unwrap(); // ex:g (a,p,c)
        MutableDataset::new(b.freeze().expect("freeze"))
    }

    #[test]
    fn using_scopes_where_to_the_named_graph() {
        // USING ex:g folds ex:g into the WHERE default graph: the DELETE template
        // (default-graph target) removes whatever the WHERE bound from ex:g. The WHERE
        // sees ex:g's (a,p,b)+(a,p,c), so the default-graph (a,p,b) is deleted but the
        // default graph's other triples (none here) and ex:g itself are not the target.
        let mut m = base_default_and_named();
        // DELETE the default-graph quad whose object the WHERE bound from ex:g.
        run(
            "DELETE { ex:a ex:p ?o } USING ex:g WHERE { ex:a ex:p ?o }",
            &mut m,
        );
        // The WHERE matched ?o ∈ {b, c} in ex:g; the DELETE removed (a,p,b) and (a,p,c)
        // from the DEFAULT graph. Default had only (a,p,b) → gone; (a,p,c) wasn't there.
        assert!(!m.contains(&QuadValues::triple(iri("a"), iri("p"), iri("b"))));
        // ex:g is untouched (USING only scopes the WHERE, not the delete target).
        let in_g = m.quads_for_pattern(None, None, None, GraphMatchValue::Named(&iri("g")));
        assert_eq!(
            in_g.len(),
            2,
            "ex:g is the WHERE source, not the delete target"
        );
    }

    #[test]
    fn using_named_restricts_graph_var_in_where() {
        // USING NAMED ex:g makes ex:g (and only ex:g) addressable by GRAPH ?g in the
        // WHERE; the default graph of the WHERE is empty (no plain USING).
        let mut m = base_default_and_named();
        run(
            "INSERT { ex:hit ex:in ?g } USING NAMED ex:g WHERE { GRAPH ?g { ex:a ex:p ex:b } }",
            &mut m,
        );
        // ?g bound to ex:g (the only named graph in the USING NAMED set) → one insert.
        assert!(m.contains(&QuadValues::triple(iri("hit"), iri("in"), iri("g"))));
    }

    #[test]
    fn using_nonexistent_graph_matches_nothing() {
        // USING <absent> → the WHERE default graph is empty → no solutions → no-op,
        // not an error.
        let mut m = mut_with(&[("a", "p", "b")]);
        run(
            "DELETE { ex:a ex:p ?o } USING ex:absent WHERE { ex:a ex:p ?o }",
            &mut m,
        );
        // Nothing matched in the empty WHERE dataset → the base is unchanged.
        assert!(m.contains(&QuadValues::triple(iri("a"), iri("p"), iri("b"))));
    }

    #[test]
    fn with_scopes_where_and_targets_the_named_graph() {
        // WITH ex:g: the WHERE matches in ex:g, and the delete/insert quads (no
        // explicit graph) target ex:g too. Seed a quad in ex:g and a decoy in the
        // default graph with the same s/p/o; only the ex:g one is rewritten.
        let mut b = RdfDatasetBuilder::new();
        let s = b.intern_iri(&format!("{EX}a")).unwrap();
        let p = b.intern_iri(&format!("{EX}p")).unwrap();
        let o = b.intern_iri(&format!("{EX}b")).unwrap();
        let g = b.intern_iri(&format!("{EX}g")).unwrap();
        b.push_quad(s, p, o, None).unwrap(); // default-graph decoy (a,p,b)
        b.push_quad(s, p, o, Some(g)).unwrap(); // ex:g (a,p,b)
        let mut m = MutableDataset::new(b.freeze().expect("freeze"));

        run(
            "WITH ex:g DELETE { ?s ex:p ?o } INSERT { ?s ex:q ?o } WHERE { ?s ex:p ?o }",
            &mut m,
        );

        // The default-graph decoy is untouched (WITH scoped the WHERE to ex:g).
        assert!(m.contains(&QuadValues::triple(iri("a"), iri("p"), iri("b"))));
        // In ex:g: (a,p,b) gone, (a,q,b) present, both keyed to ex:g (the WITH graph).
        assert!(m.contains(&QuadValues::quad(iri("a"), iri("q"), iri("b"), iri("g"))));
        let in_g = m.quads_for_pattern(None, None, None, GraphMatchValue::Named(&iri("g")));
        assert_eq!(in_g.len(), 1);
        assert_eq!(in_g[0].p, iri("q"));
    }

    #[test]
    fn later_operation_sees_earlier_effect() {
        // INSERT then DELETE WHERE in one request: the DELETE must see the inserted
        // quad (operations apply in order over the shared `m`).
        let mut m = mut_with(&[]);
        run(
            "INSERT DATA { ex:a ex:p ex:b } ; DELETE WHERE { ?s ex:p ?o }",
            &mut m,
        );
        assert!(
            quad_set(&m).is_empty(),
            "the second op saw the first's insert"
        );
    }

    // ── property-function / custom-aggregate admission (an UPDATE's WHERE is a
    //    triple-pattern context exactly like a query's — see `delete_insert`'s
    //    `plan_where_pattern` call) ────────────────────────────────────────────

    /// An unregistered `AGG(<iri>, …)` reached through an UPDATE's `WHERE` (nested
    /// inside a sub-`SELECT`'s `GROUP BY`) must be refused at PREPARE time —
    /// before `m.freeze()`'s snapshot is even evaluated — under the AGGREGATE
    /// diagnostic code, and it must spend
    /// EXACTLY ZERO of a governed request's budget: every dimension `QueryGovernors
    /// ::METERED` engages is asserted at zero, not merely "the request failed",
    /// because a coarse assertion would not catch an admission failure that ran
    /// after a charge had already landed.
    #[test]
    fn unregistered_aggregate_in_update_where_is_refused_with_the_aggregate_code_and_zero_charge() {
        let mut m = mut_with(&[]);
        let before = quad_set(&m);
        let cache = BoundedOrderCache::default();
        let state = Arc::new(GovernorState::new(
            &crate::governor::QueryGovernors::METERED,
        ));
        let cfg = UpdateEvalConfig {
            xpath_regex: None,
            standpoint_predicates: None,
            order_cache: &cache,
            governors: Some(&state),
            options: QueryOptions::EMPTY,
        };
        let upd = parse(
            "INSERT { ex:x ex:p ?a } WHERE { \
                 SELECT (AGG(<http://example.org/agg#nope>, ?v) AS ?a) \
                 WHERE { ex:s ex:val ?v } GROUP BY ?v \
             }",
        );
        let code = failure_code(eval_update(&upd, &mut m, None, &cfg, None).unwrap_err());
        assert_eq!(code, "native-sparql-aggregate-function");
        // Nothing applied.
        assert_eq!(
            quad_set(&m),
            before,
            "an admission refusal must apply nothing"
        );
        // And nothing was CHARGED: a refusal that ran after any charge point would
        // still leave the store untouched (mutation is applied only at the very
        // end), so the zero-mutation assertion above cannot by itself distinguish
        // "refused before evaluation" from "refused after the WHERE was fully
        // evaluated, metered, and then discarded". The governor ledger can.
        for &dimension in ResourceDimension::ALL {
            assert_eq!(
                state.consumed_in(dimension),
                0,
                "an admission refusal consumed {dimension:?}, so evaluation ran after all"
            );
        }
    }

    /// The regression control for the test above: an unregistered PROPERTY-FUNCTION
    /// call reached through the identical UPDATE `WHERE` position must still report
    /// the property-function code, not the aggregate code the fix above introduces.
    #[test]
    fn unregistered_property_function_in_update_where_still_reports_the_property_function_code() {
        let mut m = mut_with(&[]);
        let cache = BoundedOrderCache::default();
        // A namespace-declared relation with NOTHING registered under it: the
        // specific IRI still parses as a call node (the namespace claims it), and
        // is refused as unregistered — see
        // `property_fn_eval::an_unregistered_iri_under_a_configured_namespace_is_refused_before_evaluation`
        // for the query-path twin this mirrors.
        let registry = crate::property_fn::PropertyFunctionRegistry::new();
        let options = QueryOptions {
            env: &crate::extension_env::ExtensionEnv::over_relations(registry)
                .expect("the fixture declarations read cleanly"),
            ..QueryOptions::EMPTY
        };
        let cfg = UpdateEvalConfig {
            xpath_regex: None,
            standpoint_predicates: None,
            order_cache: &cache,
            governors: None,
            options,
        };
        let parser_options = purrdf_sparql_algebra::ParserOptions {
            extension_fn_namespaces: vec![],
            property_fn_namespaces: vec!["http://example.org/pf/".to_owned()],
            property_fn_iris: Vec::new(),
        };
        let upd = SparqlParser::new()
            .parse_update_with(
                "PREFIX ex: <http://example.org/>\n\
                 INSERT { ex:x ex:p ?a } WHERE { ex:s <http://example.org/pf/split> ?a }",
                &parser_options,
            )
            .expect("update parses: the namespace claims the predicate as a call node");
        let code = failure_code(eval_update(&upd, &mut m, None, &cfg, None).unwrap_err());
        assert_eq!(code, "native-sparql-property-function");
    }

    /// A custom aggregate that IS registered, called with the wrong argument count,
    /// through an UPDATE's `WHERE` — the arity-mismatch admission failure must
    /// carry the aggregate code too, not just the unregistered-IRI case.
    #[test]
    fn custom_aggregate_arity_mismatch_in_update_where_carries_the_aggregate_code() {
        let mut m = mut_with(&[]);
        let cache = BoundedOrderCache::default();
        let mut registry = crate::agg_fn::AggregateRegistry::default();
        registry.register_statistical_aggregates("http://example.org/agg#");
        let options = QueryOptions {
            env: &crate::extension_env::ExtensionEnv::over_aggregates(registry.clone())
                .expect("the fixture declarations read cleanly"),
            ..QueryOptions::EMPTY
        };
        let cfg = UpdateEvalConfig {
            xpath_regex: None,
            standpoint_predicates: None,
            order_cache: &cache,
            governors: None,
            options,
        };
        // MEDIAN is declared `Arity::Exact(1)`; supplying two positional arguments
        // is an arity mismatch, not an unregistered IRI.
        let upd = parse(
            "INSERT { ex:x ex:p ?a } WHERE { \
                 SELECT (AGG(<http://example.org/agg#MEDIAN>, ?v, ?w) AS ?a) \
                 WHERE { ex:s ex:val ?v . ex:s ex:val2 ?w } GROUP BY ?v ?w \
             }",
        );
        let code = failure_code(eval_update(&upd, &mut m, None, &cfg, None).unwrap_err());
        assert_eq!(code, "native-sparql-aggregate-function");
    }
}
