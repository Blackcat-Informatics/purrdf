// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The SPARQL side of the caller-supplied HTTP exchange behind `SERVICE` federation and
//! `LOAD`.
//!
//! The host seam is [`purrdf_http::HttpExchange`], re-exported by this crate: the method,
//! the target, the ordered headers and the body go in, and an [`HttpOutcome`] or a typed
//! [`HttpFailure`] comes out. The evaluator sends `GET` and `POST` only.
//!
//! Two adapters consume it:
//!
//! - [`HttpRemoteQuerySource`] is a portable [`ServiceResolver`]: it builds the SPARQL
//!   Protocol POST, delegates the exchange, and decodes the
//!   `application/sparql-results+json` response with the wasm-clean
//!   [`purrdf_sparql_results::from_json`] reader.
//! - [`HttpGraphResolver`] is a portable [`GraphResolver`]: it builds the `LOAD` GET,
//!   follows redirects itself (each hop re-authorized), and hands the body to a
//!   caller-supplied [`DocumentDecoder`], since this crate carries no RDF parser.
//!
//! # An opaque redirect is refused, never guessed at
//!
//! A browser asked not to follow redirects reports one as status 0 with no headers. That
//! is not a response, so it is not a [`HttpResponse`]: the host reports
//! [`HttpOutcome::OpaqueRedirect`], and `SERVICE` refuses it as
//! [`RemoteError::OpaqueRedirect`] while `LOAD` refuses it as [`LoadError::OpaqueRedirect`].
//! Both are failures of the invocation, so the `SILENT` forms absorb them.
//!
//! # A host that cannot cancel
//!
//! Honouring [`HttpExchangeRequest::stop`] is optional. A host that ignores it is still
//! bounded at per-request granularity: the evaluator polls the signal and charges the
//! request before dispatch, and inspects the outcome when the exchange returns, so it
//! reaches the same governor outcome with the same number of exchanges. The one
//! difference for `SERVICE` is the certificate a truncation carries
//! (`vectors/sparql-governors/`, the `service-*-transport-cancel-mid-exchange` pair). A
//! host that abandons the exchange leaves the rows in hand as the true output's first
//! rows, so `is_positional_prefix` stays `true` and the caller may resume under a higher
//! ceiling. A host that completes it has its response discarded, so those rows are
//! missing from the middle of the answer and `is_positional_prefix` is `false`. Every row
//! returned is established in both cases. See
//! [`crate::remote::ServiceResolver::resolve`] for the same contract over the `SERVICE`
//! seam.
//!
//! # This module never reads a clock
//!
//! Both bounds it carries are *data handed to the host*: the per-request [`Duration`]
//! timeout and the executing query's [`StopSignal`]. Neither is compared against a time
//! source here — the timeout is a number the host enforces, and the signal is polled
//! for a decision the caller's own governor already made. The single clock read on the
//! governor path lives in [`crate::governor::WallDeadline`] and nowhere else, which is
//! what keeps these adapters deterministic and portable.
//!
//! # Host network boundary
//!
//! [`SecureHostNetworkProfileV1`] authorizes the exact request URL before every
//! `SERVICE`, `LOAD`, and visible `LOAD` redirect hop. It does not make DNS or HTTP a
//! capability of this portable crate. The host still owns the network boundary:
//!
//! - resolve every hostname and reject every disallowed resolved address, including
//!   loopback, link-local, private-range and cloud-metadata destinations, immediately
//!   before connecting; pin that decision to the connection so a DNS rebinding answer
//!   cannot replace the authorized address;
//! - disable automatic redirects, or expose an equivalent redirect outcome, so the
//!   resolver can authorize the next URL before another exchange. An opaque redirect is
//!   refused rather than followed;
//! - send profile and credential headers only to the exact catalogued origin whose
//!   profile supplied them. A redirect is a new authorization and never inherits the
//!   previous hop's credentials;
//! - enforce [`HttpExchangeRequest::timeout`] while connecting, reading headers and
//!   reading the body, and impose a deployment response-size limit before buffering.
//!   This crate cannot enforce a byte limit after an unbounded host allocation has
//!   already happened.

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use purrdf_core::{RdfDataset, TrippedGovernor};
use purrdf_http::{
    HttpBodyError, HttpExchange, HttpExchangeRequest, HttpFailure, HttpMethod, HttpOutcome,
    HttpResponse, HttpStatus, HttpStop,
};
use purrdf_lex::allocation::{Admission, Memory};
use purrdf_sparql_algebra::Variable;

use crate::governor::StopSignal;
use crate::remote::{
    AdmittedRemoteError, RemoteError, ResolvedBindings, ResultsDecodeCause, ServiceRequest,
    ServiceResolutionError, ServiceResolver,
};
use crate::service::{ServiceCapabilities, ServiceCapability, ServiceCatalog, ServiceProfile};
use crate::update::{FetchAdmission, GraphResolveRequest, GraphResolver, LoadError};
use crate::workspace::LexicalFrame;

/// The default per-request timeout for a federated `SERVICE` call, and for a `LOAD`
/// fetch whose catalog profile names none.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// The most redirect hops one `LOAD` follows: generous enough for a real document
/// mirror, small enough that a redirect loop fails fast. A redirect past it fails the
/// `LOAD` as a transport failure.
pub const MAX_LOAD_REDIRECTS: u32 = 5;

/// The stable identifier of [`SecureHostNetworkProfileV1`].
pub const SECURE_HOST_NETWORK_PROFILE_V1: &str = "purrdf-secure-host-network-v1";

/// Version 1 of the secure policy for host-backed SPARQL network effects.
///
/// The profile always carries a [`ServiceCatalog`]. The catalog is deny by default;
/// callers must list each reachable destination, or make the separate
/// [`Self::allow_unlisted`] decision. It deliberately does not classify IP addresses:
/// the [`HttpExchange`] host must enforce the resolved-address boundary documented on
/// this module, at connection time.
#[derive(Debug, Clone, Default)]
pub struct SecureHostNetworkProfileV1 {
    catalog: ServiceCatalog,
}

impl SecureHostNetworkProfileV1 {
    /// This profile's stable identifier.
    pub const ID: &'static str = SECURE_HOST_NETWORK_PROFILE_V1;

    /// Secure version 1 over `catalog`.
    #[must_use]
    pub const fn new(catalog: ServiceCatalog) -> Self {
        Self { catalog }
    }

    /// Allow unlisted destinations under `profile`.
    ///
    /// This is intentionally separate from [`Self::new`]: constructing a secure profile
    /// from an empty catalog denies every destination, and adding listed destinations
    /// never widens it to unknown ones.
    #[must_use]
    pub fn allow_unlisted(mut self, profile: ServiceProfile) -> Self {
        self.catalog = self.catalog.allow_unlisted(profile);
        self
    }

    /// The catalog every network effect is authorized against.
    #[must_use]
    pub const fn catalog(&self) -> &ServiceCatalog {
        &self.catalog
    }

    fn into_catalog(self) -> ServiceCatalog {
        self.catalog
    }
}

/// The default User-Agent a federated `SERVICE` request identifies itself with.
///
/// Built from the crate's own version at compile time, so it names the release that
/// actually sent the request rather than a literal that went stale the first time the
/// version moved.
pub const DEFAULT_USER_AGENT: &str = concat!(
    "purrdf-sparql-eval/",
    env!("CARGO_PKG_VERSION"),
    " (SERVICE federation)"
);

/// The `SERVICE` error `failure` is. `endpoint` builds the target's text, and is asked
/// only for the variants that name it.
///
/// | [`HttpFailure`] | `SERVICE` | `LOAD` |
/// |---|---|---|
/// | `Transport` | [`RemoteError::Transport`] | [`LoadError::Transport`] |
/// | `Denied` | [`RemoteError::HostDenied`] | [`LoadError::HostDenied`] |
/// | `Fault` | [`RemoteError::HostFault`] | [`LoadError::Fault`] |
/// | `Decode` | [`RemoteError::Decode`] | [`LoadError::Decode`] |
/// | `Governed` | [`RemoteError::Governed`] | [`LoadError::Governed`] |
/// | `GovernedAfterCompletion` | [`RemoteError::GovernedAfterCompletion`] | [`LoadError::Governed`] |
/// | `ExchangeIdExhausted` | [`RemoteError::ExchangeIdExhausted`] | [`LoadError::ExchangeIdExhausted`] |
///
/// `Governed` and `ExchangeIdExhausted` are never silenced. `GovernedAfterCompletion`
/// withdraws the positional-prefix claim of a `SERVICE` partial answer.
fn service_error<E>(
    failure: HttpFailure,
    endpoint: impl FnOnce() -> Result<String, E>,
) -> Result<RemoteError, E> {
    Ok(match failure {
        HttpFailure::Transport(message) => RemoteError::Transport(message),
        HttpFailure::Denied(message) => RemoteError::HostDenied {
            endpoint: endpoint()?,
            message,
        },
        HttpFailure::Fault(message) => RemoteError::HostFault {
            endpoint: endpoint()?,
            message,
        },
        HttpFailure::Decode(message) => RemoteError::Decode(message),
        HttpFailure::Governed(governor) => RemoteError::Governed(governor),
        HttpFailure::GovernedAfterCompletion(governor) => {
            RemoteError::GovernedAfterCompletion(governor)
        }
        HttpFailure::ExchangeIdExhausted => RemoteError::ExchangeIdExhausted,
        unknown => RemoteError::HostFault {
            endpoint: endpoint()?,
            message: unknown.to_string(),
        },
    })
}

/// The `LOAD` error `failure` is; see [`service_error`] for the table.
fn load_error(failure: HttpFailure) -> LoadError {
    match failure {
        HttpFailure::Transport(message) => LoadError::Transport(message),
        HttpFailure::Denied(message) => LoadError::HostDenied(message),
        HttpFailure::Fault(message) => LoadError::Fault(message),
        HttpFailure::Decode(message) => LoadError::Decode(message),
        HttpFailure::Governed(governor) | HttpFailure::GovernedAfterCompletion(governor) => {
            LoadError::Governed(governor)
        }
        HttpFailure::ExchangeIdExhausted => LoadError::ExchangeIdExhausted,
        unknown => LoadError::Fault(unknown.to_string()),
    }
}

/// Why a `SERVICE` exchange produced no body.
enum ServiceBodyFailure {
    /// The classified error, whose text is already built.
    Error(RemoteError),
    /// A non-success status whose target uses the admitted allocation path.
    Status(HttpStatus),
}

/// The SPARQL Results body a `SERVICE` exchange produced, or the failure it is.
fn service_body(
    endpoint: &str,
    result: Result<HttpOutcome, HttpFailure>,
) -> Result<Vec<u8>, ServiceBodyFailure> {
    let outcome = result.map_err(|failure| {
        let Ok(error) = service_error(failure, || Ok::<_, Infallible>(endpoint.to_owned()));
        ServiceBodyFailure::Error(error)
    })?;
    match outcome {
        HttpOutcome::Response(response) if response.status.is_success() => Ok(response.body),
        HttpOutcome::Response(response) => Err(ServiceBodyFailure::Status(response.status)),
        HttpOutcome::OpaqueRedirect => {
            Err(ServiceBodyFailure::Error(RemoteError::OpaqueRedirect {
                endpoint: endpoint.to_owned(),
            }))
        }
        HttpOutcome::Dataset(_) | HttpOutcome::DatasetFailure(_) => {
            Err(ServiceBodyFailure::Error(RemoteError::HostFault {
                endpoint: endpoint.to_owned(),
                message: "the host answered a SERVICE request with a dataset".to_owned(),
            }))
        }
        _ => Err(ServiceBodyFailure::Error(RemoteError::HostFault {
            endpoint: endpoint.to_owned(),
            message: "the host answered a SERVICE request with an unknown outcome".to_owned(),
        })),
    }
}

/// Parses a fetched `LOAD` document into a frozen dataset.
///
/// This crate carries no RDF parser, so the host that installs an [`HttpGraphResolver`]
/// supplies one. A text-only host supplies its verbatim message as
/// [`LoadError::Decode`].
pub trait DocumentDecoder {
    /// Parse `body`, whose `Content-Type` was `media_type` as received, resolving
    /// relative IRIs against `base`.
    ///
    /// # Errors
    ///
    /// Returns the original parser diagnostic, storage refusal or host message.
    fn decode(
        &self,
        body: &[u8],
        media_type: &str,
        base: &str,
    ) -> Result<Arc<RdfDataset>, LoadError>;
}

impl<F> DocumentDecoder for F
where
    F: Fn(&[u8], &str, &str) -> Result<Arc<RdfDataset>, String>,
{
    fn decode(
        &self,
        body: &[u8],
        media_type: &str,
        base: &str,
    ) -> Result<Arc<RdfDataset>, LoadError> {
        self(body, media_type, base).map_err(LoadError::Decode)
    }
}

/// A [`GraphResolver`] that fetches each `LOAD` source over an injected [`HttpExchange`]
/// and parses it with an injected [`DocumentDecoder`].
///
/// # Policy comes before every hop
///
/// With a [`ServiceCatalog`] installed, every hop the resolver follows — the source and
/// every location a redirect names — is authorized against it before the exchange is
/// asked. A host that follows redirects itself shows the resolver only the first hop, so a
/// host must return each redirect to the resolver for every destination to pass catalog
/// authorization: a `LOAD`
/// needs [`ServiceCapability::Network`] (and [`ServiceCapability::Credentials`] for a
/// credential), exactly the policy a `SERVICE` meets, and a refusal is the catalog's
/// [`LoadError::Denied`] with nothing fetched. The authorized profile supplies the hop's
/// headers, credential, User-Agent and timeout, so a redirect to another origin carries
/// only what that origin's own profile grants.
///
/// # Redirects are followed here
///
/// A response with a redirect status ([`HttpStatus::is_redirect`]) and a `Location` is
/// followed by this resolver, not by the host: the location is resolved against the
/// response's [`HttpResponse::final_url`], or the hop's IRI when the host reports none
/// (RFC 3986 §5.2), re-authorized, and fetched as a fresh exchange, up to
/// [`MAX_LOAD_REDIRECTS`] hops. Each further hop is a host fetch admitted against the
/// request's `RemoteRequests` ceiling through [`GraphResolver::resolve_admitted`] before it
/// is dispatched, and the request's stop signal is polled after every completed hop,
/// before its response is classified. Missing, unresolvable and excessive redirects
/// report [`LoadError::MissingLocation`], [`LoadError::Redirect`] and
/// [`LoadError::RedirectLimit`] respectively. An
/// [`HttpOutcome::OpaqueRedirect`] is [`LoadError::OpaqueRedirect`].
///
/// # The document
///
/// A `2xx` response is parsed by the decoder with its `Content-Type` and with the
/// response's [`HttpResponse::final_url`] as the base, or the hop's IRI when the host
/// reports none. A `2xx` response without a `Content-Type` reports
/// [`LoadError::MissingContentType`]. Other terminal statuses report
/// [`LoadError::HttpStatus`]. An [`HttpOutcome::Dataset`] is the document
/// as it stands.
#[derive(Debug, Clone)]
pub struct HttpGraphResolver<E, D> {
    exchange: E,
    decoder: D,
    accept: String,
    timeout: Duration,
    user_agent: Option<String>,
    catalog: Option<ServiceCatalog>,
}

impl<E, D> HttpGraphResolver<E, D> {
    /// A resolver that asks `exchange` for each document with `accept` as its `Accept`
    /// header, parses it with `decoder`, uses the default 30s timeout, sends no
    /// User-Agent of its own, and applies no per-service policy.
    #[must_use]
    pub fn new(exchange: E, decoder: D, accept: impl Into<String>) -> Self {
        Self::compatibility_v4_unrestricted(exchange, decoder, accept)
    }

    /// The v4-compatible unrestricted resolver.
    ///
    /// This preserves [`Self::new`]'s behavior for existing callers. It is unsafe for an
    /// untrusted `LOAD` source unless the exchange applies an equivalent policy itself;
    /// new host-backed code should use [`Self::secure_v1`].
    #[must_use]
    pub fn compatibility_v4_unrestricted(
        exchange: E,
        decoder: D,
        accept: impl Into<String>,
    ) -> Self {
        Self {
            exchange,
            decoder,
            accept: accept.into(),
            timeout: DEFAULT_TIMEOUT,
            user_agent: None,
            catalog: None,
        }
    }

    /// A resolver governed by the version 1 secure host-network profile.
    #[must_use]
    pub fn secure_v1(
        exchange: E,
        decoder: D,
        accept: impl Into<String>,
        profile: SecureHostNetworkProfileV1,
    ) -> Self {
        Self::compatibility_v4_unrestricted(exchange, decoder, accept)
            .with_secure_network_profile(profile)
    }

    /// Override the per-request timeout. A per-service [`ServiceProfile::with_timeout`]
    /// overrides this in turn.
    #[must_use]
    pub const fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Send `user_agent` with every fetch. A per-service profile's User-Agent overrides
    /// it in turn.
    #[must_use]
    pub fn with_user_agent(mut self, user_agent: impl Into<String>) -> Self {
        self.user_agent = Some(user_agent.into());
        self
    }

    /// Gate every hop through `catalog`, and take each hop's headers, credential,
    /// timeout and User-Agent from the profile it authorizes.
    #[must_use]
    pub fn with_catalog(self, catalog: ServiceCatalog) -> Self {
        self.with_secure_network_profile(SecureHostNetworkProfileV1::new(catalog))
    }

    /// Apply the version 1 secure host-network profile to every fetch and visible
    /// redirect hop.
    #[must_use]
    pub fn with_secure_network_profile(mut self, profile: SecureHostNetworkProfileV1) -> Self {
        self.catalog = Some(profile.into_catalog());
        self
    }

    /// The per-service policy, when one is configured.
    #[must_use]
    pub const fn catalog(&self) -> Option<&ServiceCatalog> {
        self.catalog.as_ref()
    }
}

impl<E: HttpExchange, D: DocumentDecoder> HttpGraphResolver<E, D> {
    /// Fetch one hop: the response, or the document the host already holds.
    fn fetch(
        &self,
        iri: &str,
        stop: Option<&dyn StopSignal>,
        admission: Option<&dyn FetchAdmission>,
    ) -> Result<Result<HttpResponse, Arc<RdfDataset>>, LoadError> {
        let profile = match &self.catalog {
            Some(catalog) => Some(
                catalog
                    .authorize(
                        iri,
                        ServiceCapabilities::granting([ServiceCapability::Network]),
                    )
                    .map_err(LoadError::Denied)?,
            ),
            None => None,
        };
        let profile_headers = match profile {
            Some(profile) => profile
                .request_headers_with_memory(&mut Memory::new(
                    &mut purrdf_lex::allocation::Resident,
                ))
                .map_err(LoadError::Storage)?,
            None => Vec::new(),
        };
        let user_agent = profile
            .and_then(ServiceProfile::user_agent)
            .or(self.user_agent.as_deref());
        let accept = [("accept", self.accept.as_str())];
        let with_agent;
        let fixed_headers: &[(&'static str, &str)] = match user_agent {
            Some(agent) => {
                with_agent = [accept[0], ("user-agent", agent)];
                &with_agent
            }
            None => &accept,
        };
        if let Some(admission) = admission {
            admission.admit().map_err(LoadError::Governed)?;
        }
        let poll = move || stop.and_then(StopSignal::poll);
        let outcome = self
            .exchange
            .exchange(HttpExchangeRequest {
                method: HttpMethod::Get,
                target: iri,
                fixed_headers,
                profile_headers: &profile_headers,
                body: &[],
                timeout: profile
                    .and_then(ServiceProfile::timeout)
                    .unwrap_or(self.timeout),
                stop: stop.map(|_| HttpStop::new(&poll)),
            })
            .map_err(load_error)?;
        match outcome {
            HttpOutcome::Response(response) => Ok(Ok(response)),
            HttpOutcome::Dataset(dataset) => Ok(Err(dataset)),
            HttpOutcome::DatasetFailure(cause) => Err(cause.into()),
            HttpOutcome::OpaqueRedirect => Err(LoadError::OpaqueRedirect(iri.to_owned())),
            _ => Err(LoadError::Fault(
                "the host answered a LOAD fetch with an unknown outcome".to_owned(),
            )),
        }
    }
}

impl<E: HttpExchange, D: DocumentDecoder> GraphResolver for HttpGraphResolver<E, D> {
    fn resolve(&self, request: GraphResolveRequest<'_>) -> Result<Arc<RdfDataset>, LoadError> {
        self.resolve_admitted(request, &|| Ok(()))
    }

    fn resolve_admitted(
        &self,
        request: GraphResolveRequest<'_>,
        admission: &dyn FetchAdmission,
    ) -> Result<Arc<RdfDataset>, LoadError> {
        let mut iri = request.iri.to_owned();
        let mut hops = 0_u32;
        loop {
            // The evaluator charged the first fetch; every redirect hop is admitted here.
            let hop_admission = (hops > 0).then_some(admission);
            let fetched = self.fetch(&iri, request.stop, hop_admission)?;
            if let Some(cause) = request.stop.and_then(StopSignal::poll) {
                return Err(LoadError::Governed(TrippedGovernor::Stopped { cause }));
            }
            let response = match fetched {
                Ok(response) => response,
                Err(dataset) => return Ok(dataset),
            };
            if response.status.is_redirect() {
                let Some(location) = response.header("location") else {
                    return Err(LoadError::MissingLocation {
                        iri,
                        status: response.status,
                    });
                };
                hops += 1;
                if hops > MAX_LOAD_REDIRECTS {
                    let location = Memory::new(&mut purrdf_lex::allocation::Resident)
                        .string(location)
                        .map_err(LoadError::Storage)?;
                    return Err(LoadError::RedirectLimit {
                        iri,
                        location,
                        status: response.status,
                        attempted: hops,
                        limit: MAX_LOAD_REDIRECTS,
                    });
                }
                let base = response.final_url.as_deref().unwrap_or(&iri);
                iri = redirect_target(base, location, response.status)?;
                continue;
            }
            if !response.status.is_success() {
                return Err(LoadError::HttpStatus {
                    iri,
                    status: response.status,
                });
            }
            let Some(media_type) = response.header("content-type") else {
                return Err(LoadError::MissingContentType {
                    iri,
                    status: response.status,
                });
            };
            let base = response.final_url.as_deref().unwrap_or(&iri);
            return self.decoder.decode(&response.body, media_type, base);
        }
    }
}

/// The IRI a redirect from `from` to `location` names: the location resolved against
/// the URL the response came from (RFC 3986 §5.2).
fn redirect_target(from: &str, location: &str, status: HttpStatus) -> Result<String, LoadError> {
    use purrdf_lex::allocation::{Memory, Resident};
    let mut resident = Resident;
    let mut memory = Memory::new(&mut resident);
    match purrdf_iri::parse(from).and_then(|base| base.resolve(location)) {
        Ok(target) => memory.string(target.as_str()).map_err(LoadError::Storage),
        Err(cause) => Err(LoadError::Redirect {
            base: memory.string(from).map_err(LoadError::Storage)?,
            location: memory.string(location).map_err(LoadError::Storage)?,
            status,
            cause: memory.boxed(cause).map_err(LoadError::Storage)?,
        }),
    }
}

/// The response body of a `SERVICE` exchange under the grant that priced it.
#[derive(Debug)]
enum HttpStorage {
    Native { _frame: LexicalFrame },
    Certified { _grant: crate::WorkspaceAllocation },
}

/// Immutable response bytes retaining the exchange's original allocation grant.
#[derive(Debug)]
pub(crate) struct AdmittedHttpBody {
    body: Vec<u8>,
    /// Held only so that the grant outlives the bytes.
    _storage: HttpStorage,
}

impl AdmittedHttpBody {
    /// Borrow the original bytes while their grant remains live.
    pub(crate) fn bytes(&self) -> &[u8] {
        &self.body
    }
}

/// The error of a non-success status, its target built under a frame of its own.
fn status_error(
    target: &str,
    status: HttpStatus,
    workspace: &crate::WorkspaceCapability,
) -> Result<ServiceResolutionError, ServiceResolutionError> {
    let mut frame = LexicalFrame::new(workspace);
    let iri = Memory::new(&mut frame)
        .string(target)
        .map_err(|error| frame.storage_error(error, "remote response IRI"))?;
    Ok(ServiceResolutionError::Invocation(
        AdmittedRemoteError::native(RemoteError::HttpStatus { iri, status }, frame)?,
    ))
}

/// What [`HttpExchange::exchange_with_memory`] answered, under the frame it built in.
fn native_body(
    target: &str,
    result: Result<Vec<u8>, HttpBodyError>,
    mut frame: LexicalFrame,
) -> Result<AdmittedHttpBody, ServiceResolutionError> {
    if let Some(error) = frame.take_failure() {
        return Err(error.into());
    }
    // The target's text is new storage under the host's own frame.
    let retain_target = |frame: &mut LexicalFrame| {
        let live = frame.admitted_bytes();
        Memory::resume(frame, live).string(target)
    };
    let error = match result {
        Ok(body) => {
            return Ok(AdmittedHttpBody {
                body,
                _storage: HttpStorage::Native { _frame: frame },
            });
        }
        Err(HttpBodyError::Storage(error)) => {
            return Err(frame.storage_error(error, "SERVICE producer").into());
        }
        Err(HttpBodyError::Status(status)) => {
            let workspace = frame.workspace().clone();
            drop(frame);
            return Err(status_error(target, status, &workspace)?);
        }
        Err(HttpBodyError::Failure(failure)) => {
            service_error(failure, || retain_target(&mut frame))
        }
        Err(HttpBodyError::OpaqueRedirect) => {
            retain_target(&mut frame).map(|endpoint| RemoteError::OpaqueRedirect { endpoint })
        }
        Err(unknown) => retain_target(&mut frame).map(|endpoint| RemoteError::HostFault {
            endpoint,
            message: unknown.to_string(),
        }),
    };
    let error = error.map_err(|error| frame.storage_error(error, "SERVICE producer"))?;
    Err(ServiceResolutionError::Invocation(
        AdmittedRemoteError::native(error, frame)?,
    ))
}

/// The body of one `SERVICE` exchange, priced before or as it is produced.
///
/// The host's [`HttpExchange::exchange_with_memory`] is asked first. A host without it
/// is asked through [`HttpExchange::exchange`], under a bounded workspace only after its
/// [`HttpExchange::workspace_certificate`] is charged, and its outcome maps onto the
/// `SERVICE` seam: a `2xx` response is the body; any other status is
/// [`RemoteError::HttpStatus`]; [`HttpOutcome::OpaqueRedirect`] is
/// [`RemoteError::OpaqueRedirect`]; a dataset is [`RemoteError::HostFault`]; and each
/// [`HttpFailure`] is the variant [`service_error`] names.
///
/// # Errors
///
/// Refuses an unpriced opaque exchange before calling it.
pub(crate) fn exchange_admitted<E: HttpExchange + ?Sized>(
    exchange: &E,
    request: HttpExchangeRequest<'_>,
    workspace: &crate::WorkspaceCapability,
) -> Result<AdmittedHttpBody, ServiceResolutionError> {
    let mut frame = LexicalFrame::new(workspace);
    let native = {
        let admission: &mut dyn Admission = &mut frame;
        exchange.exchange_with_memory(request, &mut Memory::new(admission))
    };
    if let Some(result) = native {
        return native_body(request.target, result, frame);
    }
    if let Some(error) = frame.take_failure() {
        return Err(error.into());
    }
    drop(frame);
    let grant = if workspace.is_bounded() {
        let peak_bytes = exchange
            .workspace_certificate(request)
            .ok_or(crate::EvalError::WorkspaceUnpriced("opaque HTTP exchange"))?;
        Some(workspace.charge(peak_bytes)?)
    } else {
        None
    };
    match service_body(request.target, exchange.exchange(request)) {
        Ok(body) => Ok(AdmittedHttpBody {
            body,
            _storage: match grant {
                Some(grant) => HttpStorage::Certified { _grant: grant },
                None => HttpStorage::Native {
                    _frame: LexicalFrame::new(workspace),
                },
            },
        }),
        Err(ServiceBodyFailure::Status(status)) => {
            drop(grant);
            Err(status_error(request.target, status, workspace)?)
        }
        Err(ServiceBodyFailure::Error(error)) => {
            Err(ServiceResolutionError::Invocation(match grant {
                Some(grant) => AdmittedRemoteError::certified(error, grant, workspace)?,
                None => AdmittedRemoteError::native(error, LexicalFrame::new(workspace))?,
            }))
        }
    }
}

impl<T: HttpExchange> HttpRemoteQuerySource<T> {
    fn resolve_native(
        &self,
        request: ServiceRequest<'_>,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<crate::remote::AdmittedResolvedBindings, ServiceResolutionError> {
        use crate::remote::AdmittedResolvedBindings;
        if let Some(trip) = request.stop_trip() {
            return Err(crate::remote::invocation_error(trip, workspace)?);
        }
        let ServiceRequest {
            endpoint,
            query_text,
            stop,
            max_intermediate_cells,
            ..
        } = request;
        struct Headers {
            values: Vec<(String, String)>,
            _frame: LexicalFrame,
        }
        let mut frame = LexicalFrame::new(workspace);
        let profile = {
            let mut memory = Memory::new(&mut frame);
            match &self.catalog {
                Some(catalog) => catalog
                    .authorize_with_memory(
                        endpoint,
                        ServiceCapabilities::granting([
                            ServiceCapability::Query,
                            ServiceCapability::Network,
                        ]),
                        &mut memory,
                    )
                    .map(Some),
                None => Ok(None),
            }
        };
        let profile = match profile {
            Ok(profile) => profile,
            Err(error) => return Err(crate::remote::build_error(error, frame)),
        };
        let headers = {
            let live = frame.admitted_bytes();
            let mut memory = Memory::resume(&mut frame, live);
            match profile {
                Some(profile) => {
                    profile
                        .request_headers_with_memory(&mut memory)
                        .map_err(|error| {
                            memory
                                .admission_mut()
                                .storage_error(error, "SERVICE HTTP headers")
                        })?
                }
                None => Vec::new(),
            }
        };
        let headers = Headers {
            values: headers,
            _frame: frame,
        };
        let fixed_headers = [
            ("content-type", "application/sparql-query"),
            ("accept", "application/sparql-results+json"),
            (
                "user-agent",
                profile
                    .and_then(ServiceProfile::user_agent)
                    .unwrap_or(&self.user_agent),
            ),
        ];
        let signal = stop.map(|signal| &**signal);
        let poll = move || signal.and_then(StopSignal::poll);
        let body = exchange_admitted(
            &self.exchange,
            HttpExchangeRequest {
                method: HttpMethod::Post,
                target: endpoint,
                fixed_headers: &fixed_headers,
                profile_headers: &headers.values,
                body: query_text.as_bytes(),
                timeout: profile
                    .and_then(ServiceProfile::timeout)
                    .unwrap_or(self.timeout),
                stop: signal.map(|_| HttpStop::new(&poll)),
            },
            workspace,
        )?;
        if let Some(cause) = stop.and_then(|signal| signal.poll()) {
            return Err(crate::remote::invocation_error(
                RemoteError::GovernedAfterCompletion(TrippedGovernor::Stopped { cause }),
                workspace,
            )?);
        }
        // Decode under its ORIGINAL producer frame, holding the original HTTP
        // body and request headers until every decoder-owned value has settled.
        let mut frame = LexicalFrame::new(workspace);
        let parsed = {
            let mut memory = Memory::new(&mut frame);
            purrdf_sparql_results::from_json_with_memory(
                body.bytes(),
                max_intermediate_cells,
                &mut memory,
            )
        };
        let parsed = match parsed {
            Ok(parsed) => parsed,
            Err(purrdf_sparql_results::ReadError::Storage(error)) => {
                return Err(ServiceResolutionError::Operational(
                    frame.storage_error(error, "SERVICE results JSON"),
                ));
            }
            Err(purrdf_sparql_results::ReadError::Lexical(error)) => {
                if let purrdf_sparql_results::Error::JsonRelease { cause, .. }
                | purrdf_sparql_results::Error::TermRelease { cause, .. }
                | purrdf_sparql_results::Error::Storage(cause) = &error
                {
                    let cause = *cause;
                    // Destroy every original decoder payload before its frame
                    // can release the grant. Physical refusal never formats a
                    // replacement invocation diagnostic or requests more storage.
                    drop(error);
                    return Err(ServiceResolutionError::Operational(
                        frame.storage_error(cause, "SERVICE results JSON"),
                    ));
                }

                // The decoder's own values move into the cause. The endpoint
                // text and cause box are new storage under the same frame.
                let mut retain = |cause| {
                    let live = frame.admitted_bytes();
                    let mut memory = Memory::resume(&mut frame, live);
                    let admitted = memory
                        .string(endpoint)
                        .and_then(|endpoint| memory.boxed(cause).map(|cause| (endpoint, cause)));
                    admitted
                        .map(|(endpoint, cause)| RemoteError::ResultsDecode { endpoint, cause })
                        .map_err(|error| {
                            ServiceResolutionError::Operational(
                                frame.storage_error(error, "SERVICE results decode failure"),
                            )
                        })
                };
                let remote = match error {
                    purrdf_sparql_results::Error::Json(cause) => {
                        retain(ResultsDecodeCause::Json(cause))?
                    }
                    purrdf_sparql_results::Error::Format(cause) => {
                        retain(ResultsDecodeCause::Format(cause))?
                    }
                    purrdf_sparql_results::Error::LanguageTag {
                        format,
                        language,
                        cause,
                    } => retain(ResultsDecodeCause::LanguageTag {
                        format,
                        language,
                        cause,
                    })?,
                    error => {
                        // The JSON decoder raises no other lexical refusal for a
                        // malformed document; an unnamed one keeps its rendering.
                        let live = frame.admitted_bytes();
                        let text = Memory::resume(&mut frame, live)
                            .format(&format_args!(
                                "SPARQL-results JSON from <{endpoint}>: {error}"
                            ))
                            .map_err(|error| {
                                frame.storage_error(error, "SERVICE JSON diagnostic")
                            })?;
                        RemoteError::Decode(text)
                    }
                };
                // Decoder error scratch has died; a conservative original
                // grant remains until the retained invocation diagnostic dies.
                return Err(ServiceResolutionError::Invocation(
                    AdmittedRemoteError::native(remote, frame)?,
                ));
            }
        };
        let attempted = if parsed.truncated {
            let rows = u64::try_from(parsed.solutions.rows.len())
                .map_err(|_| crate::EvalError::WorkspaceBoundOverflow)?;
            let columns = u64::try_from(parsed.solutions.variables.len().max(1))
                .map_err(|_| crate::EvalError::WorkspaceBoundOverflow)?;
            Some(
                rows.checked_add(1)
                    .and_then(|rows| rows.checked_mul(columns))
                    .ok_or(crate::EvalError::WorkspaceBoundOverflow)?,
            )
        } else {
            None
        };
        let live = frame.admitted_bytes();
        let bindings = {
            let mut memory = Memory::resume(&mut frame, live);
            let mut variables = Vec::new();
            for name in &parsed.solutions.variables {
                let name = workspace.authored_text(name)?;
                memory
                    .push(&mut variables, Variable::from_admitted(name))
                    .map_err(|error| {
                        memory
                            .admission_mut()
                            .storage_error(error, "SERVICE result variables")
                    })?;
            }
            for name in parsed.solutions.variables {
                memory.release_string(name).map_err(|error| {
                    memory
                        .admission_mut()
                        .storage_error(error, "SERVICE decoded variable release")
                })?;
            }
            // The original outer variable-vector capacity remains conservatively
            // charged until this response is destroyed. No census fee occurs.
            ResolvedBindings {
                variables,
                rows: parsed.solutions.rows,
                cell_limit_exceeded_at: attempted,
            }
        };
        Ok(AdmittedResolvedBindings::from_native(
            bindings, frame, workspace,
        ))
    }
}

/// A [`ServiceResolver`] that forwards queries to a remote SPARQL endpoint over
/// an injected [`HttpExchange`]. Reusable across endpoints because the endpoint URL
/// is per-call.
///
/// # The v4 compatibility path is unrestricted
///
/// [`Self::new`] retains its v4 behavior and delegates to the explicitly named
/// [`Self::compatibility_v4_unrestricted`] constructor: it contacts whatever endpoint it
/// is handed. New host-backed code should use [`Self::secure_v1`].
/// [`Self::with_catalog`] turns on per-service
/// policy: every request must then be authorized for
/// [`ServiceCapability::Query`] **and** [`ServiceCapability::Network`] — the second
/// because this source is precisely the one that opens a socket — and the authorized
/// profile supplies the request's extra headers, credential, timeout and User-Agent.
#[derive(Debug, Clone)]
pub struct HttpRemoteQuerySource<T> {
    exchange: T,
    timeout: Duration,
    user_agent: String,
    catalog: Option<ServiceCatalog>,
}

impl<T> HttpRemoteQuerySource<T> {
    /// A source with the default 30s timeout and no per-service policy.
    #[must_use]
    pub fn new(exchange: T) -> Self {
        Self::compatibility_v4_unrestricted(exchange)
    }

    /// The v4-compatible unrestricted source.
    ///
    /// It contacts any endpoint supplied by the query. Keep it only where the caller has
    /// made that compatibility decision; new host-backed code should use
    /// [`Self::secure_v1`].
    #[must_use]
    pub fn compatibility_v4_unrestricted(exchange: T) -> Self {
        Self {
            exchange,
            timeout: DEFAULT_TIMEOUT,
            user_agent: DEFAULT_USER_AGENT.to_owned(),
            catalog: None,
        }
    }

    /// A source governed by the version 1 secure host-network profile.
    #[must_use]
    pub fn secure_v1(exchange: T, profile: SecureHostNetworkProfileV1) -> Self {
        Self::compatibility_v4_unrestricted(exchange).with_secure_network_profile(profile)
    }

    /// Override the per-request timeout. A per-service
    /// [`ServiceProfile::with_timeout`] overrides this in turn.
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Gate every request through `catalog`, and take each request's headers,
    /// credential, timeout and User-Agent from the profile it authorizes.
    #[must_use]
    pub fn with_catalog(self, catalog: ServiceCatalog) -> Self {
        self.with_secure_network_profile(SecureHostNetworkProfileV1::new(catalog))
    }

    /// Apply the version 1 secure host-network profile to every request.
    #[must_use]
    pub fn with_secure_network_profile(mut self, profile: SecureHostNetworkProfileV1) -> Self {
        self.catalog = Some(profile.into_catalog());
        self
    }

    /// The per-service policy, when one is configured.
    #[must_use]
    pub const fn catalog(&self) -> Option<&ServiceCatalog> {
        self.catalog.as_ref()
    }
}

impl<T> ServiceResolver for HttpRemoteQuerySource<T>
where
    T: HttpExchange,
{
    crate::remote::resident_service_resolve!(
    /// # The signal is polled before the exchange is touched
    ///
    /// An already-expired deadline **prevents** the request: the poll below happens before
    /// [`HttpExchange::exchange`] is called, so a caller whose budget is spent never issues
    /// a request it cannot wait for. The signal is then handed to the host in
    /// [`HttpExchangeRequest::stop`], which is the only way it can act during the exchange
    /// itself.
    ///
    /// # …and the policy is applied before it, too
    ///
    /// The [`ServiceCatalog`] authorization below likewise happens before
    /// [`HttpExchange::exchange`], so a service denied [`ServiceCapability::Network`] does
    /// not have its socket opened and then discarded — the host is never reached at
    /// all. That ordering is the entire difference between a policy and an audit log.
    );
    fn resolve_admitted(
        &self,
        request: ServiceRequest<'_>,
        workspace: crate::WorkspaceCapability,
    ) -> Result<crate::remote::AdmittedResolvedBindings, ServiceResolutionError> {
        self.resolve_native(request, &workspace)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    /// The default User-Agent is the one the host is actually handed, and it names this
    /// crate's own version — observed on the wire rather than read off the constant, so a
    /// constructor that stopped using the constant would fail here too.
    #[test]
    fn default_user_agent_names_the_crate_version() {
        let seen: Mutex<Option<String>> = Mutex::new(None);
        let exchange = |request: HttpExchangeRequest<'_>| -> Result<HttpOutcome, HttpFailure> {
            *seen.lock().expect("lock") = request.fixed_header("user-agent").map(str::to_owned);
            Ok(HttpOutcome::Response(HttpResponse::new(
                HttpStatus::OK,
                br#"{"head":{"vars":[]},"results":{"bindings":[]}}"#.to_vec(),
            )))
        };
        let source = HttpRemoteQuerySource::new(exchange);
        source
            .resolve(ServiceRequest::new(
                "http://example.org/sparql",
                "SELECT * WHERE { ?s ?p ?o }",
            ))
            .expect("the host answers an empty result");
        let agent = seen
            .lock()
            .expect("lock")
            .clone()
            .expect("the host was called with a User-Agent");
        assert!(
            agent.contains(env!("CARGO_PKG_VERSION")),
            "the default User-Agent {agent:?} does not name version {}",
            env!("CARGO_PKG_VERSION")
        );
        assert_eq!(
            agent,
            format!(
                "purrdf-sparql-eval/{} (SERVICE federation)",
                env!("CARGO_PKG_VERSION")
            )
        );
    }
}
