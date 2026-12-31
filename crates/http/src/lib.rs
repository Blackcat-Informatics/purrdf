// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! `purrdf-http` — the HTTP exchange a host supplies to PurRDF.
//!
//! Optimization guide: <https://blackcat-informatics.github.io/purrdf/guides/crates/http.html>
//!
//! [`HttpExchange`] takes a method, target, ordered headers and body. It returns
//! an [`HttpOutcome`] or a typed [`HttpFailure`].
//!
//! - [`HttpOutcome::Response`] carries the status, response headers, body and
//!   the URL the host finally fetched.
//! - [`HttpOutcome::OpaqueRedirect`] reports a redirect whose status and
//!   `Location` the host cannot see.
//! - [`HttpOutcome::Dataset`] carries a dataset the host already holds.
//! - [`HttpOutcome::DatasetFailure`] carries the diagnostic when the host
//!   cannot freeze that dataset.
//!
//! A host failure is never encoded as an HTTP status.
//!
//! The crate holds no HTTP client. It reads no clock and no entropy, touches no file
//! and starts no thread, so it builds for `wasm32-unknown-unknown` as it stands.
//!
//! # Implementing the exchange
//!
//! A function or closure of the right signature is an [`HttpExchange`]. A type
//! implements [`HttpExchange::exchange`], and may add the two provided methods that
//! serve a caller with a bounded memory budget.
//!
//! ```
//! use purrdf_http::{
//!     HttpExchange, HttpExchangeRequest, HttpFailure, HttpMethod, HttpOutcome,
//!     HttpResponse, HttpStatus,
//! };
//!
//! let exchange = |request: HttpExchangeRequest<'_>| -> Result<HttpOutcome, HttpFailure> {
//!     if request.method != HttpMethod::Delete {
//!         return Err(HttpFailure::Denied(format!(
//!             "this host does not carry out {}",
//!             request.method.as_str()
//!         )));
//!     }
//!     Ok(HttpOutcome::Response(HttpResponse::new(HttpStatus::OK, Vec::new())))
//! };
//! let outcome = exchange.exchange(HttpExchangeRequest {
//!     method: HttpMethod::Delete,
//!     target: "https://example.org/item",
//!     fixed_headers: &[],
//!     profile_headers: &[],
//!     body: &[],
//!     timeout: std::time::Duration::from_secs(10),
//!     stop: None,
//! });
//! assert!(matches!(outcome, Ok(HttpOutcome::Response(_))));
//! ```

use std::sync::Arc;
use std::time::Duration;

use purrdf_core::{RdfDataset, RdfDiagnostic, StopCause, TrippedGovernor};
use purrdf_lex::allocation::{Admission, Memory, StorageError};

/// The method of an [`HttpExchangeRequest`] (RFC 9110 section 9; PATCH is RFC 5789).
///
/// A host that does not carry out a method answers [`HttpFailure::Denied`] and sends
/// nothing. It never substitutes another method.
///
/// The answer to a [`Self::Head`] request has an empty [`HttpResponse::body`],
/// whatever its `content-length` header says.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum HttpMethod {
    /// `GET`.
    Get,
    /// `POST`.
    Post,
    /// `PUT`.
    Put,
    /// `PATCH`.
    Patch,
    /// `DELETE`.
    Delete,
    /// `HEAD`.
    Head,
}

impl HttpMethod {
    /// The method's token as it appears on the request line.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Patch => "PATCH",
            Self::Delete => "DELETE",
            Self::Head => "HEAD",
        }
    }
}

/// The caller's stop signal for one exchange: a borrowed poll function.
///
/// # The latching contract
///
/// Once [`Self::poll`] returns `Some(cause)`, it returns `Some` of the same cause on
/// every later call. The function given to [`Self::new`] must keep that rule.
///
/// Polling observes a decision the caller already made. It does not require the
/// host to read a clock.
#[derive(Clone, Copy)]
pub struct HttpStop<'a> {
    poll: &'a (dyn Fn() -> Option<StopCause> + Send + Sync + 'a),
}

impl<'a> HttpStop<'a> {
    /// The signal that `poll` answers. `poll` must latch.
    #[must_use]
    pub const fn new(poll: &'a (dyn Fn() -> Option<StopCause> + Send + Sync + 'a)) -> Self {
        Self { poll }
    }

    /// The cause, if the signal has fired.
    #[must_use]
    pub fn poll(self) -> Option<StopCause> {
        (self.poll)()
    }
}

impl core::fmt::Debug for HttpStop<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("HttpStop").finish_non_exhaustive()
    }
}

/// One request handed to an [`HttpExchange`].
///
/// The headers come in two runs, in send order: [`Self::fixed_headers`], which the
/// caller sets for the operation (lower-case names), then [`Self::profile_headers`],
/// which a per-destination profile adds. [`Self::headers`] yields both runs in order.
///
/// The `Debug` form carries header names and the body length, never a header value or
/// the body.
#[derive(Clone, Copy)]
pub struct HttpExchangeRequest<'a> {
    /// The request method.
    pub method: HttpMethod,
    /// The absolute URL the request is sent to.
    pub target: &'a str,
    /// The headers the caller sets for the operation, in send order, with lower-case
    /// names.
    pub fixed_headers: &'a [(&'static str, &'a str)],
    /// Per-destination headers the host must send **in addition to** the fixed
    /// headers, in this exact order.
    ///
    /// Repeated names are legal HTTP and are preserved rather than merged; a host
    /// appends each pair rather than setting by name, or a multi-valued header loses
    /// all but its last value.
    ///
    /// A credential arrives in this field. A host that sends the fixed headers and
    /// drops these sends an unauthenticated request, and the endpoint's rejection
    /// looks like an ordinary failure. Send every pair.
    pub profile_headers: &'a [(String, String)],
    /// The request body; empty when the request has none.
    pub body: &'a [u8],
    /// The per-request timeout the host enforces.
    pub timeout: Duration,
    /// The caller's stop signal, or `None` when the caller set neither a deadline nor
    /// a cancellation.
    ///
    /// A host that can abandon an in-flight exchange polls this wherever it would
    /// otherwise wait, and fails with [`HttpFailure::Governed`] once it fires. It is
    /// the only signal that can act during the exchange, since the caller is blocked
    /// in [`HttpExchange::exchange`] for its whole duration.
    ///
    /// Honouring it is optional: not every HTTP client can cancel a request it has
    /// issued. A host that completes the exchange after the signal fired returns its
    /// outcome, or [`HttpFailure::GovernedAfterCompletion`] when it discards it.
    pub stop: Option<HttpStop<'a>>,
}

impl<'a> HttpExchangeRequest<'a> {
    /// Every header in send order: the fixed run, then the profile run.
    pub fn headers(&self) -> impl Iterator<Item = (&'a str, &'a str)> + 'a {
        let fixed = self.fixed_headers;
        let profile = self.profile_headers;
        fixed.iter().map(|&(name, value)| (name, value)).chain(
            profile
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_str())),
        )
    }

    /// The value of the fixed header `name` (matched without regard to ASCII case),
    /// or `None` when the caller did not set it.
    #[must_use]
    pub fn fixed_header(&self, name: &str) -> Option<&'a str> {
        self.fixed_headers
            .iter()
            .find(|(fixed, _)| fixed.eq_ignore_ascii_case(name))
            .map(|&(_, value)| value)
    }
}

// Hand-written so a header value — possibly a credential — never reaches a log.
impl core::fmt::Debug for HttpExchangeRequest<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let header_names: Vec<&str> = self.headers().map(|(name, _)| name).collect();
        f.debug_struct("HttpExchangeRequest")
            .field("method", &self.method)
            .field("target", &self.target)
            .field("headers", &header_names)
            .field("body_len", &self.body.len())
            .field("timeout", &self.timeout)
            .field("stop", &self.stop.is_some())
            .finish()
    }
}

/// A response status code, `100` through `599` (RFC 9110 section 15).
///
/// A host that saw no status (a browser's opaque redirect reports `0`) reports
/// [`HttpOutcome::OpaqueRedirect`] instead; no status value stands for one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HttpStatus(u16);

impl HttpStatus {
    /// `200 OK`.
    pub const OK: Self = Self(200);
    /// `302 Found`.
    pub const FOUND: Self = Self(302);

    /// The status `code`, or `None` when it is not a three-digit code from `100`
    /// through `599`.
    #[must_use]
    pub const fn new(code: u16) -> Option<Self> {
        if code >= 100 && code <= 599 {
            Some(Self(code))
        } else {
            None
        }
    }

    /// The numeric code.
    #[must_use]
    pub const fn code(self) -> u16 {
        self.0
    }

    /// Whether the status is a success (`2xx`).
    #[must_use]
    pub const fn is_success(self) -> bool {
        self.0 >= 200 && self.0 < 300
    }

    /// Whether the status is one the Fetch standard follows to its `Location`: `301`,
    /// `302`, `303`, `307` or `308` (WHATWG Fetch, "redirect status"). `304 Not
    /// Modified` and the other `3xx` codes are not.
    #[must_use]
    pub const fn is_redirect(self) -> bool {
        matches!(self.0, 301 | 302 | 303 | 307 | 308)
    }
}

impl core::fmt::Display for HttpStatus {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "HTTP {}", self.0)
    }
}

/// A response the host received for an [`HttpExchangeRequest`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct HttpResponse {
    /// The response status.
    pub status: HttpStatus,
    /// The response headers in the order received; names compare without regard to
    /// ASCII case.
    pub headers: Vec<(String, String)>,
    /// The whole response body. Empty in the answer to a [`HttpMethod::Head`]
    /// request, whatever its `content-length` header says.
    pub body: Vec<u8>,
    /// The URL the host finally fetched, when the host followed redirects of its own
    /// and can report where it ended. `None` means the response answers the request's
    /// own target.
    ///
    /// Relative references in the body resolve against this URL. Redirect hops a host
    /// follows itself are not authorized by the caller: a host that must keep every
    /// hop under the caller's policy returns each redirect as a response.
    pub final_url: Option<String>,
}

impl HttpResponse {
    /// A response with `status` and `body`, no headers and no final URL.
    #[must_use]
    pub const fn new(status: HttpStatus, body: Vec<u8>) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body,
            final_url: None,
        }
    }

    /// Append the response header `name: value`.
    #[must_use]
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    /// Record the URL the host finally fetched.
    #[must_use]
    pub fn with_final_url(mut self, url: impl Into<String>) -> Self {
        self.final_url = Some(url.into());
        self
    }

    /// The first value of the response header `name`, matched without regard to ASCII
    /// case.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// What an [`HttpExchange`] produced for a request it carried out.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum HttpOutcome {
    /// The response the host received.
    Response(HttpResponse),
    /// The host was redirected and cannot see the redirect's status or `Location`: the
    /// opaque-redirect response a browser returns for a request sent without following
    /// redirects. A caller refuses it rather than guessing at the target.
    OpaqueRedirect,
    /// The host answered a fetch with a dataset it already holds, parsed by the host
    /// itself. A caller that asked for bytes treats it as a host fault.
    Dataset(Arc<RdfDataset>),
    /// The host could not freeze the dataset it holds.
    DatasetFailure(RdfDiagnostic),
}

/// Why an [`HttpExchange`] produced no outcome. None of these is an HTTP status: a
/// status the host received is an [`HttpResponse`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum HttpFailure {
    /// The target could not be reached or read: unreachable, refused, reset, or the
    /// host's own timeout.
    Transport(String),
    /// The host refused the request by its own policy, including a method it does not
    /// carry out. Nothing was sent.
    Denied(String),
    /// The host's handler failed to answer: it threw, rejected, or answered with
    /// something the host protocol does not define.
    Fault(String),
    /// The host received the answer and could not read it into the form the operation
    /// needs.
    Decode(String),
    /// The caller's stop signal ([`HttpExchangeRequest::stop`]) fired and the host
    /// abandoned the exchange.
    Governed(TrippedGovernor),
    /// The exchange completed after the caller's stop signal fired, and the host
    /// discarded the response.
    GovernedAfterCompletion(TrippedGovernor),
    /// The host cannot allocate another logical exchange identifier.
    ExchangeIdExhausted,
}

impl core::fmt::Display for HttpFailure {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Transport(message) => write!(f, "transport: {message}"),
            Self::Denied(message) => write!(f, "denied by the host: {message}"),
            Self::Fault(message) => write!(f, "host fault: {message}"),
            Self::Decode(message) => write!(f, "decode: {message}"),
            Self::Governed(governor) => write!(f, "exchange abandoned: {governor}"),
            Self::GovernedAfterCompletion(governor) => {
                write!(f, "response discarded after completion: {governor}")
            }
            Self::ExchangeIdExhausted => f.write_str("no further exchange identifier"),
        }
    }
}

impl std::error::Error for HttpFailure {}

impl thin_rust_error::StructuredError for HttpFailure {
    thin_rust_error::error_visit! {
        Transport(message)=>"http-transport"{"message"=>Message(message)},
        Denied(message)=>"http-denied"{"message"=>Message(message)},
        Fault(message)=>"http-fault"{"message"=>Message(message)},
        Decode(message)=>"http-decode"{"message"=>Message(message)},
        Governed(governor)=>"http-governed"{"governor"=>Record(governor)},
        GovernedAfterCompletion(governor)=>"http-governed-after-completion"{"governor"=>Record(governor)},
        ExchangeIdExhausted=>"http-exchange-id-exhausted"{},
    }
}

/// Why [`HttpExchange::exchange_with_memory`] produced no body.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum HttpBodyError {
    /// The caller's memory refused storage, or the allocator did.
    Storage(StorageError),
    /// The exchange failed.
    Failure(HttpFailure),
    /// The host received a status other than success (`2xx`).
    Status(HttpStatus),
    /// The host was redirected and cannot see the redirect's status or `Location`.
    OpaqueRedirect,
}

thin_rust_error::variant_from!(HttpBodyError { Storage(StorageError) });
thin_rust_error::variant_from!(HttpBodyError { Failure(HttpFailure) });

impl core::fmt::Display for HttpBodyError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Storage(error) => error.fmt(f),
            Self::Failure(failure) => failure.fmt(f),
            Self::Status(status) => write!(f, "the exchange answered {status}"),
            Self::OpaqueRedirect => f.write_str("the exchange was redirected opaquely"),
        }
    }
}

thin_rust_error::error_sources!(
    HttpBodyError,
    patterns
        Self::Storage(cause) => cause,
        Self::Failure(cause) => cause,
);

impl thin_rust_error::StructuredError for HttpBodyError {
    thin_rust_error::error_visit! {
        Storage(error) => "http-body-storage" { "cause" => Cause(error) },
        Failure(failure) => "http-body-failure" { "cause" => Cause(failure) },
        Status(status) => "http-body-status" { "status" => Unsigned(u128::from(status.code())) },
        OpaqueRedirect => "http-body-opaque-redirect" {},
    }
}

/// The host's HTTP exchange.
///
/// Native programs implement it with any HTTP client, and WebAssembly hosts with
/// `fetch`. A host that follows no redirects itself returns each redirect as the
/// response it is.
///
/// # Callers with a bounded memory budget
///
/// Such a caller asks, in order:
///
/// 1. [`Self::exchange_with_memory`]: a host that builds its body through the given
///    memory answers `Some`;
/// 2. [`Self::workspace_certificate`]: a host that states a bound has the bound charged
///    and is then asked through [`Self::exchange`];
/// 3. otherwise it refuses the exchange without calling it.
pub trait HttpExchange {
    /// Carry out `request`.
    ///
    /// # Errors
    ///
    /// The [`HttpFailure`] that explains why the host produced no outcome.
    fn exchange(&self, request: HttpExchangeRequest<'_>) -> Result<HttpOutcome, HttpFailure>;

    /// The certified peak of live bytes of an opaque [`Self::exchange`] of `request`,
    /// response body and dynamic error included. `None`, the default, states no bound.
    fn workspace_certificate(&self, _request: HttpExchangeRequest<'_>) -> Option<u64> {
        None
    }

    /// Carry out `request` and build the body of its successful response in `memory`.
    ///
    /// `None`, the default, means this host has no such path. A host that answers
    /// `None` has sent nothing and retains nothing from `memory`.
    ///
    /// A host that answers `Some` allocates the body, and every buffer and error
    /// message it creates, through `memory`. Input the caller owns is borrowed.
    ///
    /// # Errors
    ///
    /// [`HttpBodyError::Storage`] when `memory` refuses, and otherwise the variant
    /// that says why there is no body.
    fn exchange_with_memory(
        &self,
        _request: HttpExchangeRequest<'_>,
        _memory: &mut Memory<'_, dyn Admission>,
    ) -> Option<Result<Vec<u8>, HttpBodyError>> {
        None
    }
}

impl<F> HttpExchange for F
where
    F: for<'a> Fn(HttpExchangeRequest<'a>) -> Result<HttpOutcome, HttpFailure>,
{
    fn exchange(&self, request: HttpExchangeRequest<'_>) -> Result<HttpOutcome, HttpFailure> {
        self(request)
    }
}
