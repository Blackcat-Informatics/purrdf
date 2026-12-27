// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! RFC-3986 URI + RFC-3987 IRI parser/validator.
//!
//! The component split follows the canonical RFC-3986 Appendix B regular
//! expression, hand-rolled (no `regex` dependency — this crate is wasm-clean and
//! zero-dep). Each component is then validated character-by-character against the
//! permitted grammar class for that component. We validate a **superset** in IRI
//! mode (RFC-3987 adds `ucschar`/`iprivate` to the URI character classes) and the
//! strict ASCII subset in URI mode.

use crate::error::{IriError, Result};
use crate::host::Mode;
use crate::scan::{
    ByteClass, ByteRun, byte_run_count, byte_runs, count_runs, find_byte, find_byte2, in_runs,
    needle_table,
};
use core::ops::Range;
use purrdf_lex::percent;

/// A parsed, validated IRI (or URI) with byte-offset spans for each component.
///
/// The original text is kept **verbatim** (Constitution C0.1 — the IR stores
/// literals/IRIs lexically). Component accessors return borrowed slices; nothing
/// is re-encoded at parse time. [`normalize`](crate::Iri::normalize) produces a
/// new `Iri` with RFC-3986 §6.2.2 syntax-based normalization applied.
///
/// # Examples
///
/// ```rust
/// let iri = purrdf_iri::parse("http://example.org/a/b?x=1#frag")?;
/// assert_eq!(iri.as_str(), "http://example.org/a/b?x=1#frag");
/// assert_eq!(iri.scheme(), Some("http"));
/// assert_eq!(iri.authority(), Some("example.org"));
/// assert_eq!(iri.path(), "/a/b");
/// assert_eq!(iri.query(), Some("x=1"));
/// assert_eq!(iri.fragment(), Some("frag"));
/// assert!(iri.has_scheme());
/// # Ok::<(), purrdf_iri::IriError>(())
/// ```
#[derive(Clone, PartialEq, Eq)]
pub struct Iri {
    pub(crate) text: String,
    pub(crate) scheme: Option<Range<usize>>,
    pub(crate) authority: Option<Range<usize>>,
    pub(crate) path: Range<usize>,
    pub(crate) query: Option<Range<usize>>,
    pub(crate) fragment: Option<Range<usize>>,
}

impl Iri {
    /// Copy the validated value without repeating recognition, admitting its
    /// actual lexical buffer through the original memory before allocation.
    /// # Errors
    /// Returns the original layout, admission or allocator refusal.
    pub fn clone_with_memory<S: purrdf_lex::allocation::Admission + ?Sized>(
        &self,
        memory: &mut purrdf_lex::allocation::Memory<'_, S>,
    ) -> core::result::Result<Self, purrdf_lex::allocation::StorageError> {
        Ok(Self {
            text: memory.string_with_progress(&self.text)?,
            scheme: self.scheme.clone(),
            authority: self.authority.clone(),
            path: self.path.clone(),
            query: self.query.clone(),
            fragment: self.fragment.clone(),
        })
    }

    /// The full IRI text, verbatim.
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// Move the validated verbatim text without constructing a second copy.
    /// Native callers preserve the original account covering this allocation.
    #[must_use]
    pub fn into_text(self) -> String {
        self.text
    }

    /// Original owned text capacity, excluding the inline component ranges.
    /// This is a destruction census; it does not admit or adopt an IRI whose
    /// storage belongs to another account.
    pub fn owned_text_bytes(&self) -> usize {
        self.text.capacity()
    }

    /// The scheme (without the trailing `:`), if present.
    pub fn scheme(&self) -> Option<&str> {
        self.scheme.clone().map(|r| &self.text[r])
    }

    /// The authority (between `//` and the next `/?#`), if present. May be empty
    /// (e.g. `file:///path` has an empty authority — distinct from absent).
    pub fn authority(&self) -> Option<&str> {
        self.authority.clone().map(|r| &self.text[r])
    }

    /// The path component (always present; may be the empty string).
    pub fn path(&self) -> &str {
        &self.text[self.path.clone()]
    }

    /// The query (without the leading `?`), if present.
    pub fn query(&self) -> Option<&str> {
        self.query.clone().map(|r| &self.text[r])
    }

    /// The fragment (without the leading `#`), if present.
    pub fn fragment(&self) -> Option<&str> {
        self.fragment.clone().map(|r| &self.text[r])
    }

    /// `true` iff the IRI is absolute (has a scheme). Note RFC-3986 reserves
    /// "absolute-URI" for a scheme-bearing reference *without* a fragment; here we
    /// use the looser, more useful "has a scheme" sense and treat the fragment
    /// separately via [`Iri::fragment`].
    pub fn has_scheme(&self) -> bool {
        self.scheme.is_some()
    }

    /// The URI this IRI maps to under RFC 3987 §3.1.
    ///
    /// Every non-ASCII code point (a `ucschar` or `iprivate`) is replaced by
    /// the `%HH` escapes of its UTF-8 octets, in upper-case hexadecimal; ASCII,
    /// including existing escapes, is kept as it is. A host that contains
    /// non-ASCII is instead replaced by its IDNA ASCII form
    /// ([`idna::to_ascii_mapped`](crate::idna::to_ascii_mapped)) when it has
    /// one, and percent-encoded like the other components when it does not —
    /// the two conversions §3.1 permits for an `ireg-name`. An all-ASCII IRI
    /// maps to itself, and the result always parses under
    /// [`parse_uri`](crate::parse_uri).
    ///
    /// This is a separate, explicit step: parsing never applies it, because
    /// RFC 3987 compares IRIs code point by code point.
    ///
    /// # Examples
    ///
    /// ```rust
    /// let iri = purrdf_iri::parse("http://r\u{e9}sum\u{e9}.example.org/caf\u{e9}?q=\u{10300}")?;
    /// let uri = iri.to_uri();
    /// assert_eq!(
    ///     uri.as_str(),
    ///     "http://xn--rsum-bpad.example.org/caf%C3%A9?q=%F0%90%8C%80"
    /// );
    /// assert!(purrdf_iri::parse_uri(uri.as_str()).is_ok());
    /// # Ok::<(), purrdf_iri::IriError>(())
    /// ```
    #[must_use]
    pub fn to_uri(&self) -> Self {
        if self.text.is_ascii() {
            return self.clone();
        }
        let mut text = String::with_capacity(self.text.len() * 3);
        let scheme = self.scheme.clone().map(|r| {
            text.push_str(&self.text[r]);
            let span = 0..text.len();
            text.push(':');
            span
        });
        let authority = self.authority.clone().map(|r| {
            text.push_str("//");
            let start = text.len();
            authority_to_uri(&self.text[r], &mut text);
            start..text.len()
        });
        let start = text.len();
        percent::push_encoded(&mut text, self.path(), percent::NON_ASCII);
        let path = start..text.len();
        let query = self.query().map(|q| {
            text.push('?');
            let start = text.len();
            percent::push_encoded(&mut text, q, percent::NON_ASCII);
            start..text.len()
        });
        let fragment = self.fragment().map(|f| {
            text.push('#');
            let start = text.len();
            percent::push_encoded(&mut text, f, percent::NON_ASCII);
            start..text.len()
        });
        Self {
            text,
            scheme,
            authority,
            path,
            query,
            fragment,
        }
    }
}

/// The URI form of a validated authority: userinfo and port percent-encoded,
/// an internationalized `ireg-name` converted by IDNA where it can be and
/// percent-encoded where it cannot.
fn authority_to_uri(authority: &str, out: &mut String) {
    let (userinfo, host_port) = match find_byte(authority.as_bytes(), b'@') {
        Some(at) => (Some(&authority[..at]), &authority[at + 1..]),
        None => (None, authority),
    };
    if let Some(userinfo) = userinfo {
        percent::push_encoded(out, userinfo, percent::NON_ASCII);
        out.push('@');
    }
    // The same host/port split `validate_authority` makes: a bracketed
    // IP-literal is ASCII and passes through; otherwise the port follows the
    // last `:`.
    let (host, port) = if host_port.starts_with('[') {
        (host_port, None)
    } else {
        match host_port.rfind(':') {
            Some(colon) => (&host_port[..colon], Some(&host_port[colon + 1..])),
            None => (host_port, None),
        }
    };
    if host.is_ascii() {
        out.push_str(host);
    } else if let Some(ascii) = crate::idna::to_ascii_mapped(host) {
        out.push_str(&ascii);
    } else {
        percent::push_encoded(out, host, percent::NON_ASCII);
    }
    if let Some(port) = port {
        out.push(':');
        out.push_str(port);
    }
}

impl core::fmt::Display for Iri {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(&self.text)
    }
}

impl core::fmt::Debug for Iri {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Iri({:?})", self.text)
    }
}

/// Parse and validate an **IRI** (RFC-3987). Non-ASCII `ucschar`/`iprivate` code
/// points are permitted in the appropriate components.
///
/// # Examples
///
/// ```rust
/// // RFC-3987 permits non-ASCII code points directly.
/// let iri = purrdf_iri::parse("http://example.org/caf\u{e9}")?;
/// assert_eq!(iri.path(), "/caf\u{e9}");
///
/// // Malformed input is a typed hard error, never a degraded fallback.
/// assert!(purrdf_iri::parse("http://example.org/<bad>").is_err());
/// # Ok::<(), purrdf_iri::IriError>(())
/// ```
pub fn parse(s: &str) -> Result<Iri> {
    parse_inner(s, Mode::Iri)
}

/// Parse and validate a **URI** (RFC-3986). Non-ASCII code points are rejected
/// (they must be percent-encoded); everything else matches [`parse`].
///
/// # Examples
///
/// ```rust
/// // Strict ASCII: the percent-encoded spelling is accepted…
/// let uri = purrdf_iri::parse_uri("http://example.org/caf%C3%A9")?;
/// assert_eq!(uri.path(), "/caf%C3%A9");
///
/// // …but the raw non-ASCII code point is rejected in URI mode.
/// assert!(purrdf_iri::parse_uri("http://example.org/caf\u{e9}").is_err());
/// # Ok::<(), purrdf_iri::IriError>(())
/// ```
pub fn parse_uri(s: &str) -> Result<Iri> {
    parse_inner(s, Mode::Uri)
}

/// Validate `s` as an **IRI** and report whether it carries a scheme, without
/// building the owned [`Iri`].
///
/// Exactly `parse(s).map(|iri| iri.has_scheme())`, minus the copy of `s` that
/// answer would have been read off and then dropped. Same grammar, same errors,
/// same verdict — the internal `scan` is the single body both run, so this cannot come to
/// accept or reject anything [`parse`] does not.
///
/// This is for the caller that asks nothing but "is this acceptable, and is it
/// absolute". A query algebra's soundness walk is the motivating one: it asks that
/// of every IRI in the query, on every validation of the plan, and dropped a heap
/// `String` per IRI to read one bit.
///
/// # Errors
///
/// Whatever [`parse`] returns for the same input.
///
/// # Examples
///
/// ```rust
/// assert!(purrdf_iri::is_absolute("http://example.org/a")?);
/// assert!(!purrdf_iri::is_absolute("/a/b")?);
///
/// // Rejection is unchanged: the grammar is the one `parse` runs.
/// assert!(purrdf_iri::is_absolute("http://example.org/<bad>").is_err());
/// # Ok::<(), purrdf_iri::IriError>(())
/// ```
pub fn is_absolute(s: &str) -> Result<bool> {
    Ok(classify(s)? == IriForm::Absolute)
}

/// Whether a VALIDATED IRI reference carries a scheme — the one bit of [`Iri`] a
/// caller that only needs to accept-or-reject actually reads.
///
/// Returned by [`classify`], which runs the identical grammar [`parse`] runs and
/// stops before the owned [`Iri`] is built.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum IriForm {
    /// The reference has a scheme, so it IS an IRI (RFC-3986 §4.3).
    Absolute,
    /// The reference has no scheme and means nothing without a base (§4.2).
    Relative,
}

/// Validate `s` against the RFC-3987 IRI grammar and report only whether it is
/// absolute, WITHOUT materializing the parsed [`Iri`].
///
/// [`parse`] owns a copy of `s` so its component accessors can hand back slices; a
/// caller that asks nothing but "is this acceptable, and is it absolute" pays for
/// that copy and drops it unread. The store-once term tables of a dataset do exactly
/// that once per distinct IRI, which is once per IRI in a whole pack. Same grammar,
/// same errors — [`scan`] is the single body both entry points run.
pub(crate) fn classify(s: &str) -> Result<IriForm> {
    let spans = scan(s, Mode::Iri)?;
    Ok(Scanned { text: s, spans }.form())
}

/// The same scanner's allocation-free absolute/relative/invalid verdict.
/// `Some(true)` is absolute, `Some(false)` is a valid relative reference, and
/// `None` is malformed. Neither parsed text nor a discarded diagnostic is owned;
/// public diagnostic-producing parse APIs retain their original messages.
#[must_use]
pub fn absolute_verdict(s: &str) -> Option<bool> {
    scan_with(s, Mode::Iri, Diagnostics::Verdict)
        .ok()
        .map(|spans| spans.scheme.is_some())
}

/// Allocation-free, verbatim components recognized by the existing IRI scanner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Components<'a> {
    /// Scheme without its colon.
    pub scheme: Option<&'a str>,
    /// Authority without its slashes.
    pub authority: Option<&'a str>,
    /// Original path.
    pub path: &'a str,
    /// Query without its question mark.
    pub query: Option<&'a str>,
    /// Fragment without its hash.
    pub fragment: Option<&'a str>,
}

/// Recognize original component boundaries without copying text or diagnostics.
/// `None` is an invalid IRI reference; no normalization or decoding occurs.
pub fn components(s: &str) -> Option<Components<'_>> {
    let spans = scan_with(s, Mode::Iri, Diagnostics::Verdict).ok()?;
    Some(Scanned { text: s, spans }.components())
}

/// Keep validated spans paired with their input until a caller needs owned text.
pub(crate) struct Scanned<'a> {
    text: &'a str,
    spans: Spans,
}

impl<'a> Scanned<'a> {
    pub(crate) fn parse<S: purrdf_lex::allocation::Admission + ?Sized>(
        text: &'a str,
        memory: &mut purrdf_lex::allocation::Memory<'_, S>,
    ) -> core::result::Result<Self, IriReadError> {
        Ok(Self {
            text,
            spans: scan_admitted(text, memory)?,
        })
    }

    pub(crate) const fn form(&self) -> IriForm {
        if self.spans.scheme.is_some() {
            IriForm::Absolute
        } else {
            IriForm::Relative
        }
    }

    pub(crate) fn components(self) -> Components<'a> {
        let Self { text, spans } = self;
        Components {
            scheme: spans.scheme.map(|range| &text[range]),
            authority: spans.authority.map(|range| &text[range]),
            path: &text[spans.path],
            query: spans.query.map(|range| &text[range]),
            fragment: spans.fragment.map(|range| &text[range]),
        }
    }

    pub(crate) fn into_iri<S: purrdf_lex::allocation::Admission + ?Sized>(
        self,
        memory: &mut purrdf_lex::allocation::Memory<'_, S>,
    ) -> core::result::Result<Iri, IriReadError> {
        Ok(iri_from_spans(
            memory.string_with_progress(self.text)?,
            self.spans,
        ))
    }
}

/// A native lexical error or a physical diagnostic-storage refusal.
#[derive(Debug)]
pub enum IriReadError {
    /// The same IRI grammar error and exact message as resident recognition.
    Lexical(IriError),
    /// Original physical refusal before diagnostic allocation.
    Storage(purrdf_lex::allocation::StorageError),
}
impl thin_rust_error::StructuredError for IriReadError {
    thin_rust_error::error_visit! {
        Lexical(cause) => "iri-read-lexical" { "cause" => Cause(cause) },
        Storage(cause) => "iri-read-storage" { "cause" => Cause(cause) },
    }
}

thin_rust_error::variant_from!(IriReadError { Lexical(IriError) });
thin_rust_error::variant_from!(IriReadError { Storage(purrdf_lex::allocation::StorageError) });
impl IriReadError {
    /// Stable classification of the original grammar or storage failure.
    #[must_use]
    pub fn diagnostic_code(&self) -> &'static str {
        match self {
            Self::Lexical(error) => error.diagnostic_code(),
            Self::Storage(purrdf_lex::allocation::StorageError::Capacity(_)) => {
                "rdf-capacity-exhausted"
            }
            Self::Storage(_) => "rdf-storage-refused",
        }
    }
}
impl core::fmt::Display for IriReadError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Lexical(error) => core::fmt::Display::fmt(error, f),
            Self::Storage(error) => core::fmt::Display::fmt(error, f),
        }
    }
}
impl std::error::Error for IriReadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Lexical(error) => Some(error),
            Self::Storage(error) => Some(error),
        }
    }
}

/// Run the existing IRI recognition law under original diagnostic admission.
///
/// Successful recognition owns no parsed-text copy. Any owned grammar-error text
/// remains in `memory`; the caller retains its original grant until that error is
/// destroyed or rendered into its independently admitted terminal carrier.
///
/// # Errors
/// Returns the original grammar failure or typed physical refusal.
pub fn is_absolute_with_memory<S: purrdf_lex::allocation::Admission + ?Sized>(
    s: &str,
    memory: &mut purrdf_lex::allocation::Memory<'_, S>,
) -> core::result::Result<bool, IriReadError> {
    let memory = core::cell::RefCell::new(memory);
    let render =
        |message: core::fmt::Arguments<'_>| memory.borrow_mut().format_with_progress(&message);
    let checkpoint = |units| memory.borrow_mut().admission_mut().checkpoint(units);
    let enabled = memory.borrow().admission().progress_enabled();
    scan_with(
        s,
        Mode::Iri,
        Diagnostics::Admitted {
            render: &render,
            checkpoint: &checkpoint,
            enabled,
        },
    )
    .map(|spans| spans.scheme.is_some())
}

/// Run the native IRI verdict without constructing grammar diagnostic strings.
/// # Errors
/// Returns original storage/progress refusal; invalid grammar remains `None`.
pub fn absolute_verdict_with_memory<S: purrdf_lex::allocation::Admission + ?Sized>(
    text: &str,
    memory: &mut purrdf_lex::allocation::Memory<'_, S>,
) -> core::result::Result<Option<bool>, purrdf_lex::allocation::StorageError> {
    let memory = core::cell::RefCell::new(memory);
    let checkpoint = |units| memory.borrow_mut().admission_mut().checkpoint(units);
    let enabled = memory.borrow().admission().progress_enabled();
    match scan_with(
        text,
        Mode::Iri,
        Diagnostics::ControlledVerdict {
            checkpoint: &checkpoint,
            enabled,
        },
    ) {
        Ok(spans) => Ok(Some(spans.scheme.is_some())),
        Err(IriReadError::Lexical(_)) => Ok(None),
        Err(IriReadError::Storage(cause)) => Err(cause),
    }
}

/// Parse an IRI under its caller's original physical allocation account.
///
/// The returned text and any lexical error retain their bytes in `memory`;
/// callers keep that account until destroying or publishing the payload.
///
/// # Errors
/// Returns the original grammar error or a physical storage refusal.
pub fn parse_with_memory<S: purrdf_lex::allocation::Admission + ?Sized>(
    s: &str,
    memory: &mut purrdf_lex::allocation::Memory<'_, S>,
) -> core::result::Result<Iri, IriReadError> {
    Scanned::parse(s, memory)?.into_iri(memory)
}

pub(crate) fn parse_owned_with_memory<S: purrdf_lex::allocation::Admission + ?Sized>(
    text: String,
    memory: &mut purrdf_lex::allocation::Memory<'_, S>,
) -> core::result::Result<Iri, IriReadError> {
    match scan_admitted(&text, memory) {
        Ok(spans) => Ok(iri_from_spans(text, spans)),
        Err(error) => {
            memory.release_string(text)?;
            Err(error)
        }
    }
}

fn scan_admitted<S: purrdf_lex::allocation::Admission + ?Sized>(
    text: &str,
    memory: &mut purrdf_lex::allocation::Memory<'_, S>,
) -> core::result::Result<Spans, IriReadError> {
    let memory = core::cell::RefCell::new(memory);
    let render =
        |message: core::fmt::Arguments<'_>| memory.borrow_mut().format_with_progress(&message);
    let checkpoint = |units| memory.borrow_mut().admission_mut().checkpoint(units);
    let enabled = memory.borrow().admission().progress_enabled();
    scan_with(
        text,
        Mode::Iri,
        Diagnostics::Admitted {
            render: &render,
            checkpoint: &checkpoint,
            enabled,
        },
    )
}

fn iri_from_spans(text: String, spans: Spans) -> Iri {
    Iri {
        text,
        scheme: spans.scheme,
        authority: spans.authority,
        path: spans.path,
        query: spans.query,
        fragment: spans.fragment,
    }
}

/// Internal diagnostic storage policy; it does not change any grammar decision.
#[derive(Clone, Copy)]
pub(crate) enum Diagnostics<'a> {
    Owned,
    Verdict,
    ControlledVerdict {
        checkpoint:
            &'a dyn Fn(u64) -> core::result::Result<(), purrdf_lex::allocation::StorageError>,
        enabled: bool,
    },
    Admitted {
        render: &'a dyn Fn(
            core::fmt::Arguments<'_>,
        )
            -> core::result::Result<String, purrdf_lex::allocation::StorageError>,
        checkpoint:
            &'a dyn Fn(u64) -> core::result::Result<(), purrdf_lex::allocation::StorageError>,
        enabled: bool,
    },
}

impl Diagnostics<'_> {
    pub(crate) fn checkpoint(self, units: u64) -> core::result::Result<(), IriReadError> {
        match self {
            Self::Admitted {
                checkpoint,
                enabled: true,
                ..
            }
            | Self::ControlledVerdict {
                checkpoint,
                enabled: true,
            } => checkpoint(units).map_err(IriReadError::Storage),
            _ => Ok(()),
        }
    }
    pub(crate) fn find(
        self,
        bytes: &[u8],
        reverse: bool,
        kernel: impl Fn(&[u8]) -> Option<usize>,
    ) -> core::result::Result<Option<usize>, IriReadError> {
        if !matches!(
            self,
            Self::Admitted { enabled: true, .. } | Self::ControlledVerdict { enabled: true, .. }
        ) {
            return Ok(kernel(bytes));
        }
        if reverse {
            let mut end = bytes.len();
            while end > 0 {
                let start = end.saturating_sub(256);
                self.checkpoint((end - start) as u64)?;
                if let Some(at) = kernel(&bytes[start..end]) {
                    return Ok(Some(start + at));
                }
                end = start;
            }
        } else {
            for (index, chunk) in bytes.chunks(256).enumerate() {
                self.checkpoint(chunk.len() as u64)?;
                if let Some(at) = kernel(chunk) {
                    return Ok(Some(index * 256 + at));
                }
            }
        }
        Ok(None)
    }
    pub(crate) fn message(
        self,
        message: core::fmt::Arguments<'_>,
    ) -> core::result::Result<String, IriReadError> {
        match self {
            Self::Owned => Ok(message.to_string()),
            Self::Verdict | Self::ControlledVerdict { .. } => Ok(String::new()),
            Self::Admitted { render, .. } => render(message).map_err(IriReadError::Storage),
        }
    }
}

/// The component spans [`scan`] computes: [`Iri`] without its owned text.
struct Spans {
    scheme: Option<Range<usize>>,
    authority: Option<Range<usize>>,
    path: Range<usize>,
    query: Option<Range<usize>>,
    fragment: Option<Range<usize>>,
}

fn parse_inner(s: &str, mode: Mode) -> Result<Iri> {
    let spans = scan(s, mode)?;
    Ok(Iri {
        text: s.to_owned(),
        scheme: spans.scheme,
        authority: spans.authority,
        path: spans.path,
        query: spans.query,
        fragment: spans.fragment,
    })
}

/// Split and validate `s`'s components, returning their spans. The whole grammar
/// lives here; [`parse_inner`] adds the owned text and nothing else.
fn scan(s: &str, mode: Mode) -> Result<Spans> {
    match scan_with(s, mode, Diagnostics::Owned) {
        Ok(spans) => Ok(spans),
        Err(IriReadError::Lexical(error)) => Err(error),
        Err(IriReadError::Storage(_)) => {
            unreachable!("resident diagnostic rendering has no storage callback")
        }
    }
}

fn scan_with(
    s: &str,
    mode: Mode,
    diagnostics: Diagnostics<'_>,
) -> core::result::Result<Spans, IriReadError> {
    diagnostics.checkpoint(0)?;
    if s.is_empty() {
        return Err(IriError::Empty.into());
    }

    // ---- Component split (RFC-3986 Appendix B, hand-rolled) -------------------
    // scheme: leading run up to ':' that is a valid scheme AND the ':' is not
    // preceded by '/', '?' or '#' (those would make it part of path/authority).
    let bytes = s.as_bytes();
    let mut idx = 0usize;

    let mut scheme: Option<Range<usize>> = None;
    if let Some(colon) = if bytes.first().is_some_and(u8::is_ascii_alphabetic) {
        diagnostics
            .find(bytes, false, find_scheme_end)?
            .filter(|&at| bytes[at] == b':')
    } else {
        None
    } {
        validate_scheme_with(&s[..colon], diagnostics)?;
        scheme = Some(0..colon);
        idx = colon + 1; // skip ':'
    }

    // authority: only when the remainder starts with "//".
    let mut authority: Option<Range<usize>> = None;
    if bytes[idx..].starts_with(b"//") {
        let astart = idx + 2;
        // authority runs until the next '/', '?', '#' or end.
        let aend = astart
            + diagnostics
                .find(&bytes[astart..], false, find_authority_end)?
                .unwrap_or(bytes.len() - astart);
        validate_authority_with(&s[astart..aend], astart, mode, diagnostics)?;
        authority = Some(astart..aend);
        idx = aend;
    }

    // path: runs until '?' or '#' or end.
    let pstart = idx;
    let pend = pstart
        + diagnostics
            .find(&bytes[pstart..], false, |bytes| {
                find_byte2(bytes, b'?', b'#')
            })?
            .unwrap_or(bytes.len() - pstart);
    validate_component_with(
        &s[pstart..pend],
        pstart,
        COLON | AT | SLASH,
        false,
        mode,
        diagnostics,
    )?;
    // RFC-3986 §4.2: a relative reference with no scheme and no authority has a
    // `path-noscheme`, whose FIRST segment must not contain a ':' — otherwise the
    // reference would be ambiguous with a scheme. Reject it (hard-fail, not a
    // degraded accept). A ':' in a later segment (e.g. `foo/bar:baz`) is fine.
    if scheme.is_none() && authority.is_none() {
        let first_seg = &s[pstart..pend];
        let end = diagnostics
            .find(first_seg.as_bytes(), false, |bytes| find_byte(bytes, b'/'))?
            .unwrap_or(first_seg.len());
        if let Some(rel) = diagnostics.find(&first_seg.as_bytes()[..end], false, |bytes| {
            find_byte(bytes, b':')
        })? {
            return Err(IriError::DisallowedChar(':', pstart + rel).into());
        }
    }
    let path = pstart..pend;
    idx = pend;

    // query: '?' then until '#' or end.
    let mut query: Option<Range<usize>> = None;
    if idx < bytes.len() && bytes[idx] == b'?' {
        let qstart = idx + 1;
        let qend = qstart
            + diagnostics
                .find(&bytes[qstart..], false, |bytes| find_byte(bytes, b'#'))?
                .unwrap_or(bytes.len() - qstart);
        validate_component_with(
            &s[qstart..qend],
            qstart,
            COLON | AT | SLASH | QUESTION,
            true,
            mode,
            diagnostics,
        )?;
        query = Some(qstart..qend);
        idx = qend;
    }

    // fragment: '#' then the rest.
    let fragment: Option<Range<usize>> = if idx < bytes.len() && bytes[idx] == b'#' {
        let fstart = idx + 1;
        validate_component_with(
            &s[fstart..],
            fstart,
            COLON | AT | SLASH | QUESTION,
            false,
            mode,
            diagnostics,
        )?;
        Some(fstart..s.len())
    } else {
        None
    };

    Ok(Spans {
        scheme,
        authority,
        path,
        query,
        fragment,
    })
}

fn validate_scheme_with(
    s: &str,
    diagnostics: Diagnostics<'_>,
) -> core::result::Result<(), IriReadError> {
    let b = s.as_bytes();
    if b.is_empty() {
        return Err(IriError::MissingScheme.into());
    }
    if !b[0].is_ascii_alphabetic() {
        return Err(IriError::BadScheme(diagnostics.message(format_args!("{s}"))?).into());
    }
    for &c in &b[1..] {
        diagnostics.checkpoint(1)?;
        // scheme tail = ALPHA / DIGIT / `+` `-` `.` (ASCII-only by grammar).
        if !ascii_class(c, SCHEME_TAIL) {
            return Err(IriError::BadScheme(diagnostics.message(format_args!("{s}"))?).into());
        }
    }
    Ok(())
}

// ---- Character classes (RFC-3986 §2 / RFC-3987 §2.2) -----------------------
//
// The ASCII character classes are precomputed into a const 128-entry bitmap
// (`CLASS`, one byte per ASCII code point), so a per-character grammar check is a
// single table load + mask instead of a chain of `matches!` comparisons. The
// non-ASCII path (`ucschar`/`iprivate`) is unaffected — those code points are
// validated by range test as before.

/// `unreserved` = ALPHA / DIGIT / `-` `.` `_` `~`.
const UNRESERVED: u8 = 1 << 0;
/// `sub-delims` = `!` `$` `&` `'` `(` `)` `*` `+` `,` `;` `=`.
const SUB_DELIMS: u8 = 1 << 1;
/// The literal `:` (a `pchar`/userinfo extra).
const COLON: u8 = 1 << 2;
/// The literal `@` (a `pchar` extra).
const AT: u8 = 1 << 3;
/// The literal `/` (path segment separator; also a query/fragment extra).
const SLASH: u8 = 1 << 4;
/// The literal `?` (a query/fragment extra).
const QUESTION: u8 = 1 << 5;
/// `scheme` tail = ALPHA / DIGIT / `+` `-` `.` (after the mandatory leading ALPHA).
const SCHEME_TAIL: u8 = 1 << 6;

/// Precomputed class bitmap for the ASCII range (`0x00..=0x7F`). Built once at
/// compile time; each entry ORs together every [`UNRESERVED`]/[`SUB_DELIMS`]/…
/// class that its code point belongs to.
const CLASS: [u8; 128] = build_class_table();

const fn build_class_table() -> [u8; 128] {
    let mut table = [0u8; 128];
    let mut i = 0usize;
    while i < 128 {
        let b = i as u8;
        let mut cls = 0u8;
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            cls |= UNRESERVED;
        }
        if matches!(
            b,
            b'!' | b'$' | b'&' | b'\'' | b'(' | b')' | b'*' | b'+' | b',' | b';' | b'='
        ) {
            cls |= SUB_DELIMS;
        }
        if b == b':' {
            cls |= COLON;
        }
        if b == b'@' {
            cls |= AT;
        }
        if b == b'/' {
            cls |= SLASH;
        }
        if b == b'?' {
            cls |= QUESTION;
        }
        if b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.') {
            cls |= SCHEME_TAIL;
        }
        table[i] = cls;
        i += 1;
    }
    table
}

/// `true` iff the ASCII byte belongs to ANY class in `mask`. Non-ASCII bytes carry
/// no ASCII class and return `false`.
#[inline]
fn ascii_class(byte: u8, mask: u8) -> bool {
    byte < 0x80 && CLASS[byte as usize] & mask != 0
}

/// RFC-3987 §2.2 `ucschar` — the Unicode ranges IRIs add over URIs.
fn is_ucschar(c: char) -> bool {
    let u = c as u32;
    (0xA0..=0xD7FF).contains(&u)
        || (0xF900..=0xFDCF).contains(&u)
        || (0xFDF0..=0xFFEF).contains(&u)
        || (0x1_0000..=0x1_FFFD).contains(&u)
        || (0x2_0000..=0x2_FFFD).contains(&u)
        || (0x3_0000..=0x3_FFFD).contains(&u)
        || (0x4_0000..=0x4_FFFD).contains(&u)
        || (0x5_0000..=0x5_FFFD).contains(&u)
        || (0x6_0000..=0x6_FFFD).contains(&u)
        || (0x7_0000..=0x7_FFFD).contains(&u)
        || (0x8_0000..=0x8_FFFD).contains(&u)
        || (0x9_0000..=0x9_FFFD).contains(&u)
        || (0xA_0000..=0xA_FFFD).contains(&u)
        || (0xB_0000..=0xB_FFFD).contains(&u)
        || (0xC_0000..=0xC_FFFD).contains(&u)
        || (0xD_0000..=0xD_FFFD).contains(&u)
        || (0xE_1000..=0xE_FFFD).contains(&u)
}

/// RFC-3987 §2.2 `iprivate` — permitted only in the query component.
fn is_iprivate(c: char) -> bool {
    let u = c as u32;
    (0xE000..=0xF8FF).contains(&u)
        || (0xF_0000..=0xF_FFFD).contains(&u)
        || (0x10_0000..=0x10_FFFD).contains(&u)
}

/// Extra (beyond ASCII) chars allowed in IRI mode for a given component.
fn iri_extra_ok(c: char, allow_iprivate: bool, mode: Mode) -> bool {
    if mode == Mode::Uri {
        return false; // URIs are ASCII-only; non-ASCII must be percent-encoded.
    }
    is_ucschar(c) || (allow_iprivate && is_iprivate(c))
}

/// Validate that a component string only contains the allowed ASCII set
/// (`unreserved` / `sub-delims` plus every class in `extra_mask`), valid
/// percent-encoding, plus IRI Unicode where permitted.
///
/// The ASCII grammar check is a single [`CLASS`] table lookup + mask; only a
/// non-ASCII byte (a UTF-8 lead byte, always a char boundary here) is decoded to a
/// `char` and routed through the `ucschar`/`iprivate` range test.
pub(crate) fn validate_component(
    s: &str,
    base_off: usize,
    extra_mask: u8,
    allow_iprivate: bool,
    mode: Mode,
) -> Result<()> {
    match validate_component_with(
        s,
        base_off,
        extra_mask,
        allow_iprivate,
        mode,
        Diagnostics::Owned,
    ) {
        Ok(()) => Ok(()),
        Err(IriReadError::Lexical(cause)) => Err(cause),
        Err(IriReadError::Storage(_)) => {
            unreachable!("resident component validation has no storage callback")
        }
    }
}

pub(crate) fn validate_component_with(
    s: &str,
    base_off: usize,
    extra_mask: u8,
    allow_iprivate: bool,
    mode: Mode,
    diagnostics: Diagnostics<'_>,
) -> core::result::Result<(), IriReadError> {
    debug_assert!(
        extra_mask & !COMPONENT_EXTRAS == 0,
        "a component admits only the single-byte extra classes"
    );
    let bytes = s.as_bytes();
    let allowed = UNRESERVED | SUB_DELIMS | extra_mask;
    let mut i = 0usize;
    while i < bytes.len() {
        diagnostics.checkpoint(1)?;
        // Clean-run precheck: skip every leading byte of the next eight that the
        // per-byte arm below would accept as an ASCII class member, all at once.
        // It stops at the first byte that needs that arm — a `%`, a non-ASCII
        // lead, or a refused byte — which the arm then handles exactly as
        // before, so acceptance, errors and offsets are unchanged.
        if let Some(word) = bytes[i..].first_chunk::<CLEAN_WORD>() {
            let run = clean_prefix_len(word, extra_mask);
            i += run;
            if run == CLEAN_WORD {
                continue;
            }
        }
        let b = bytes[i];
        if b == b'%' {
            // Require exactly two following hex digits.
            if i + 3 > bytes.len()
                || !bytes[i + 1].is_ascii_hexdigit()
                || !bytes[i + 2].is_ascii_hexdigit()
            {
                return Err(IriError::BadPercentEncoding(base_off + i).into());
            }
            i += 3;
            continue;
        }
        if b < 0x80 {
            if ascii_class(b, allowed) {
                i += 1;
                continue;
            }
            return Err(IriError::DisallowedChar(b as char, base_off + i).into());
        }
        // Non-ASCII: `b` is a UTF-8 lead byte at a char boundary (the ASCII bytes
        // before it are single-byte). Decode and apply the IRI Unicode test.
        let c = s[i..].chars().next().expect("non-ASCII byte begins a char");
        if iri_extra_ok(c, allow_iprivate, mode) {
            i += c.len_utf8();
            continue;
        }
        return Err(IriError::DisallowedChar(c, base_off + i).into());
    }
    Ok(())
}

/// The width of the [`validate_component`] clean-run precheck: one `u64` of bytes.
const CLEAN_WORD: usize = 8;

/// The extra classes a component may admit beyond `unreserved` / `sub-delims`,
/// each of which is a single byte.
const COMPONENT_EXTRAS: u8 = COLON | AT | SLASH | QUESTION;

/// The [`CLASS`] members of `mask`, over all 256 byte values (non-ASCII bytes
/// carry no ASCII class).
const fn class_members(mask: u8) -> [u8; 256] {
    let mut table = [0_u8; 256];
    let mut i = 0;
    while i < CLASS.len() {
        if CLASS[i] & mask != 0 {
            table[i] = 1;
        }
        i += 1;
    }
    table
}

/// The one byte a single-byte class holds, found in [`CLASS`] so the class
/// table stays the only place the class is spelled.
#[allow(
    clippy::cast_possible_truncation,
    reason = "the index is below CLASS.len() == 128; u8::try_from is not const-callable"
)]
const fn sole_member(mask: u8) -> u8 {
    let mut found = None;
    let mut i = 0;
    while i < CLASS.len() {
        if CLASS[i] & mask != 0 {
            assert!(
                found.is_none(),
                "a single-byte class has exactly one member"
            );
            found = Some(i as u8);
        }
        i += 1;
    }
    match found {
        Some(b) => b,
        None => panic!("a single-byte class has exactly one member"),
    }
}

/// `unreserved` / `sub-delims`, the classes every component admits, as byte runs
/// derived from [`CLASS`] at compile time.
const COMPONENT_BASE_TABLE: [u8; 256] = class_members(UNRESERVED | SUB_DELIMS);
const COMPONENT_BASE_RUNS: [ByteRun; count_runs(&COMPONENT_BASE_TABLE)] =
    byte_runs(&COMPONENT_BASE_TABLE);
const COLON_BYTE: u8 = sole_member(COLON);
const AT_BYTE: u8 = sole_member(AT);
const SLASH_BYTE: u8 = sole_member(SLASH);
const QUESTION_BYTE: u8 = sole_member(QUESTION);

/// How many leading bytes of `word` are ASCII members of
/// `UNRESERVED | SUB_DELIMS | extra_mask`, as comparisons only.
///
/// Each lane is the class test written as run comparisons plus one equality
/// per admitted extra byte, OR-ed without a branch, and stored as a `0x00` /
/// `0xFF` byte. The eight lanes read as one little-endian `u64`, and its
/// trailing ones over 8 are the clean prefix. Independent byte lanes with no
/// cross-lane dependence are the shape the compiler lowers to packed byte
/// compares where the target has them.
#[allow(
    clippy::inline_always,
    reason = "the precheck must be inlined into the component loop so its lane compares \
              vectorize there rather than behind a call per eight bytes"
)]
#[allow(
    clippy::needless_bitwise_bool,
    reason = "every lane is evaluated without a branch; a lazy `||` would reintroduce \
              the per-byte branch the precheck exists to remove"
)]
#[inline(always)]
fn clean_prefix_len(word: &[u8; CLEAN_WORD], extra_mask: u8) -> usize {
    let colon = extra_mask & COLON != 0;
    let at = extra_mask & AT != 0;
    let slash = extra_mask & SLASH != 0;
    let question = extra_mask & QUESTION != 0;
    let mut lanes = [0_u8; CLEAN_WORD];
    for (lane, &b) in lanes.iter_mut().zip(word) {
        let clean = in_runs(b, &COMPONENT_BASE_RUNS)
            | (colon & (b == COLON_BYTE))
            | (at & (b == AT_BYTE))
            | (slash & (b == SLASH_BYTE))
            | (question & (b == QUESTION_BYTE));
        *lane = u8::from(clean).wrapping_neg();
    }
    (u64::from_le_bytes(lanes).trailing_ones() / u8::BITS) as usize
}

fn validate_authority_with(
    s: &str,
    base_off: usize,
    mode: Mode,
    diagnostics: Diagnostics<'_>,
) -> core::result::Result<(), IriReadError> {
    // authority = [ userinfo "@" ] host [ ":" port ]
    // Userinfo cannot contain an unescaped '@', so the first '@' delimits it.
    let (userinfo, rest, host_off) =
        match diagnostics.find(s.as_bytes(), false, |bytes| find_byte(bytes, b'@'))? {
            Some(at) => (Some(&s[..at]), &s[at + 1..], base_off + at + 1),
            None => (None, s, base_off),
        };
    if let Some(ui) = userinfo {
        // userinfo: unreserved / pct / sub-delims / ":"
        validate_component_with(ui, base_off, COLON, false, mode, diagnostics)?;
    }

    // Split host and optional port. An IP-literal host is bracketed `[...]`.
    let (host, port_off, port) = if rest.starts_with('[') {
        match diagnostics.find(rest.as_bytes(), false, |bytes| find_byte(bytes, b']'))? {
            Some(close) => {
                let host = &rest[..=close];
                let after = &rest[close + 1..];
                if after.is_empty() {
                    (host, None, None)
                } else if let Some(stripped) = after.strip_prefix(':') {
                    (host, Some(host_off + close + 2), Some(stripped))
                } else {
                    return Err(
                        IriError::BadAuthority(crate::AuthorityError::TrailingIpLiteral).into(),
                    );
                }
            }
            None => {
                return Err(
                    IriError::BadAuthority(crate::AuthorityError::UnterminatedIpLiteral).into(),
                );
            }
        }
    } else {
        match diagnostics.find(rest.as_bytes(), true, |bytes| {
            bytes.iter().rposition(|&byte| byte == b':')
        })? {
            Some(colon) => (
                &rest[..colon],
                Some(host_off + colon + 1),
                Some(&rest[colon + 1..]),
            ),
            None => (rest, None, None),
        }
    };

    crate::host::validate_host_with(host, host_off, mode, diagnostics)?;
    if let (Some(p), Some(poff)) = (port, port_off) {
        for (k, c) in p.char_indices() {
            diagnostics.checkpoint(1)?;
            if !c.is_ascii_digit() {
                return Err(IriError::DisallowedChar(c, poff + k).into());
            }
        }
        // RFC 3986 §3.2.3 defines the generic syntax as `port = *DIGIT`.
        // Transport ranges belong to a scheme's connection policy, not IRI
        // identity. Empty, long, and leading-zero digit strings remain lexical.
    }
    Ok(())
}

/// The bytes that end an authority: `/`, `?`, `#`.
const AUTHORITY_END: [u8; 256] = needle_table(b"/?#");
/// The bytes that end a scheme candidate: `:`, `/`, `?`, `#`.
const SCHEME_END: [u8; 256] = needle_table(b":/?#");

/// The first `/`, `?` or `#`: one chunked [`ByteClass`] kernel, out of line
/// so the class's runs fold in as constants.
#[inline(never)]
fn find_authority_end(bytes: &[u8]) -> Option<usize> {
    const CLASS: ByteClass<{ byte_run_count(&AUTHORITY_END) }> =
        ByteClass::from_table(AUTHORITY_END);
    CLASS.find_first(bytes)
}

/// The first `:`, `/`, `?` or `#`: one chunked [`ByteClass`] kernel.
#[inline(never)]
fn find_scheme_end(bytes: &[u8]) -> Option<usize> {
    const CLASS: ByteClass<{ byte_run_count(&SCHEME_END) }> = ByteClass::from_table(SCHEME_END);
    CLASS.find_first(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_iri_copy_preserves_component_spans_and_original_admission() {
        struct Grant {
            live: usize,
            refuse: bool,
        }
        impl purrdf_lex::allocation::Admission for Grant {
            fn resize(
                &mut self,
                live: usize,
            ) -> core::result::Result<(), purrdf_lex::allocation::StorageError> {
                if self.refuse && live != 0 {
                    return Err(purrdf_lex::allocation::StorageError::AdmissionFailed);
                }
                self.live = live;
                Ok(())
            }
        }
        for text in [
            "http://user@[2001:db8::1]:80/path%20part?x=1#frag",
            "urn:example:one",
            "../relative/path?query#fragment",
            "https://example.org/日本語?値=一#章",
        ] {
            let original = parse(text).expect("valid fixture IRI");
            let mut grant = Grant {
                live: 0,
                refuse: false,
            };
            let mut memory = purrdf_lex::allocation::Memory::new(&mut grant);
            let copy = original
                .clone_with_memory(&mut memory)
                .expect("admitted copy");
            assert_eq!(copy, original);
            assert_eq!(copy, parse(copy.as_str()).expect("independent recognition"));
            assert_eq!(memory.admitted_bytes(), copy.text.capacity());
            memory
                .release_string(copy.into_text())
                .expect("destroy original buffer");
            assert_eq!(grant.live, 0);

            grant.refuse = true;
            let refused =
                original.clone_with_memory(&mut purrdf_lex::allocation::Memory::new(&mut grant));
            assert_eq!(
                refused.expect_err("before-copy refusal"),
                purrdf_lex::allocation::StorageError::AdmissionFailed
            );
            assert_eq!(grant.live, 0);
            assert_eq!(original.as_str(), text);
        }
    }

    /// **`is_absolute` is `parse(..).map(has_scheme)`, for every input.**
    ///
    /// The whole claim the non-owning entry point rests on is that it decides
    /// EXACTLY what the owning one decides — same acceptance, same rejection, same
    /// verdict — so it is asserted as that equivalence over a corpus that reaches
    /// both answers and both failure modes, rather than as a list of expected
    /// values a later grammar change could drift away from on one side only.
    ///
    /// The corpus deliberately pairs each rejected spelling with the accepted
    /// neighbour it differs from by one construct: a scan that started refusing at
    /// the wrong place would break the pair, not just the refusal.
    #[test]
    fn is_absolute_decides_exactly_what_parse_decides() {
        const CORPUS: &[&str] = &[
            // Absolute, and the relative neighbour of each.
            "http://example.org/a/b?x=1#frag",
            "//example.org/a/b?x=1#frag",
            "urn:example:thing",
            "example:thing",
            "http://example.org/caf\u{e9}",
            "/caf\u{e9}",
            "file:///path",
            "///path",
            // Relative references that must stay relative rather than be read as
            // schemes.
            "a/b",
            "./a:b",
            "#frag",
            "?q",
            "",
            // Rejected by the grammar on BOTH sides of the scheme question: a scan
            // that stopped once it had seen a scheme would admit the first of
            // these, and one that stopped at the first segment would admit the
            // last.
            "http://example.org/<bad>",
            "<bad>",
            "a:b/c",
            "http://exa mple.org/",
        ];
        for input in CORPUS {
            let owned = parse(input).map(|iri| iri.has_scheme());
            let borrowed = is_absolute(input);
            match (&owned, &borrowed) {
                (Ok(owned), Ok(borrowed)) => assert_eq!(
                    owned, borrowed,
                    "{input:?}: `parse` says has_scheme = {owned}, `is_absolute` says {borrowed}"
                ),
                (Err(owned), Err(borrowed)) => assert_eq!(
                    owned.to_string(),
                    borrowed.to_string(),
                    "{input:?}: the two entry points must fail with the SAME error, or one of \
                     them is running a different grammar"
                ),
                _ => panic!(
                    "{input:?}: one entry point accepted and the other refused — \
                     parse: {owned:?}, is_absolute: {borrowed:?}"
                ),
            }
        }
        // Non-vacuity: the corpus must actually reach all three verdicts, or the
        // equivalence above is asserted over a corpus that proves one of them.
        let verdicts: Vec<Option<bool>> = CORPUS.iter().map(|s| is_absolute(s).ok()).collect();
        for (wanted, label) in [
            (Some(true), "an accepted ABSOLUTE reference"),
            (Some(false), "an accepted RELATIVE reference"),
            (None, "a REFUSED reference"),
        ] {
            assert!(
                verdicts.contains(&wanted),
                "the corpus never produces {label}, so the equivalence is untested there"
            );
        }
    }

    /// `validate_component` as it was before the clean-run precheck: the
    /// per-byte loop alone, kept as the oracle the precheck must not move.
    fn validate_component_reference(
        s: &str,
        base_off: usize,
        extra_mask: u8,
        allow_iprivate: bool,
        mode: Mode,
    ) -> Result<()> {
        let bytes = s.as_bytes();
        let allowed = UNRESERVED | SUB_DELIMS | extra_mask;
        let mut i = 0usize;
        while i < bytes.len() {
            let b = bytes[i];
            if b == b'%' {
                if i + 3 > bytes.len()
                    || !bytes[i + 1].is_ascii_hexdigit()
                    || !bytes[i + 2].is_ascii_hexdigit()
                {
                    return Err(IriError::BadPercentEncoding(base_off + i));
                }
                i += 3;
                continue;
            }
            if b < 0x80 {
                if ascii_class(b, allowed) {
                    i += 1;
                    continue;
                }
                return Err(IriError::DisallowedChar(b as char, base_off + i));
            }
            let c = s[i..].chars().next().expect("non-ASCII byte begins a char");
            if iri_extra_ok(c, allow_iprivate, mode) {
                i += c.len_utf8();
                continue;
            }
            return Err(IriError::DisallowedChar(c, base_off + i));
        }
        Ok(())
    }

    /// Every combination of the extra classes a component may admit.
    fn extra_masks() -> impl Iterator<Item = u8> {
        (0_u8..16).map(|bits| {
            [COLON, AT, SLASH, QUESTION]
                .iter()
                .enumerate()
                .filter(|&(k, _)| bits & (1 << k) != 0)
                .fold(0, |mask, (_, &class)| mask | class)
        })
    }

    /// The comparison form of the precheck agrees with the class table on every
    /// byte value, for every extra mask, in every lane position.
    #[test]
    fn clean_prefix_compares_match_the_class_table() {
        for extra in extra_masks() {
            let allowed = UNRESERVED | SUB_DELIMS | extra;
            for b in 0..=u8::MAX {
                let member = ascii_class(b, allowed);
                for lane in 0..CLEAN_WORD {
                    let mut word = [b'a'; CLEAN_WORD];
                    word[lane] = b;
                    let expected = if member { CLEAN_WORD } else { lane };
                    assert_eq!(
                        clean_prefix_len(&word, extra),
                        expected,
                        "byte {b:#04X} in lane {lane}, extra {extra:#04X}"
                    );
                }
            }
        }
    }

    /// Fixed-seed random components: the precheck path returns the same verdict,
    /// error and offset as the per-byte path, for every extra mask, both modes and
    /// both `iprivate` settings.
    #[test]
    fn validate_component_matches_the_per_byte_reference() {
        // Every byte class boundary in ASCII, a percent in each shape, and
        // scalars on both sides of the `ucschar`/`iprivate` edges.
        const PIECES: &[&str] = &[
            "a",
            "Z",
            "0",
            "9",
            "-",
            ".",
            "_",
            "~",
            "!",
            "$",
            "&",
            "'",
            "(",
            ")",
            "*",
            "+",
            ",",
            ";",
            "=",
            ":",
            "@",
            "/",
            "?",
            "#",
            "[",
            "]",
            " ",
            "\"",
            "<",
            ">",
            "\\",
            "^",
            "`",
            "{",
            "|",
            "}",
            "\u{7f}",
            "\u{0}",
            "\u{1f}",
            "%",
            "%4",
            "%41",
            "%4g",
            "%zz",
            "\u{a0}",
            "\u{9f}",
            "\u{e9}",
            "\u{d7ff}",
            "\u{e000}",
            "\u{f8ff}",
            "\u{f900}",
            "\u{fdd0}",
            "\u{fffd}",
            "\u{fffe}",
            "\u{10000}",
            "\u{1fffe}",
            "\u{e0fff}",
            "\u{e1000}",
            "\u{f0000}",
            "\u{10fffd}",
        ];
        let mut rng = purrdf_testkit::rng::SplitMix64::new(0x01B1_C0DE_5EED);
        let mut verdicts = [0_usize; 3];
        for len in (0..=70).chain([128, 400]) {
            for _ in 0..30 {
                let mut s = String::new();
                while s.len() < len {
                    // Mostly clean bytes, so the refusals land at every offset.
                    if rng.below_usize(5) == 0 {
                        s.push_str(PIECES[rng.below_usize(PIECES.len())]);
                    } else {
                        s.push(
                            "abcXYZ019-._~!$&'()*+,;="[rng.below_usize(24)..]
                                .chars()
                                .next()
                                .expect("ascii"),
                        );
                    }
                }
                for extra in extra_masks() {
                    for allow_iprivate in [false, true] {
                        for mode in [Mode::Iri, Mode::Uri] {
                            let got = validate_component(&s, 7, extra, allow_iprivate, mode);
                            let expected =
                                validate_component_reference(&s, 7, extra, allow_iprivate, mode);
                            assert_eq!(
                                got.as_ref().map_err(ToString::to_string),
                                expected.as_ref().map_err(ToString::to_string),
                                "{s:?} extra {extra:#04X} iprivate {allow_iprivate}"
                            );
                            verdicts[match &got {
                                Ok(()) => 0,
                                Err(IriError::DisallowedChar(..)) => 1,
                                Err(_) => 2,
                            }] += 1;
                        }
                    }
                }
            }
        }
        // Non-vacuity: the corpus accepts, refuses a character, and refuses a
        // percent-encoding.
        assert!(verdicts.iter().all(|&n| n > 0), "{verdicts:?}");
    }

    #[test]
    fn delimiter_scans_find_the_first_hit() {
        let haystack = b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa?tail#later";
        assert_eq!(find_byte2(haystack, b'?', b'#'), Some(32));
        assert_eq!(find_byte(haystack, b'#'), Some(37));
        assert_eq!(find_authority_end(haystack), Some(32));
        assert_eq!(find_scheme_end(b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"), None);
        assert_eq!(find_scheme_end(b"http://x"), Some(4));
    }

    /// The const `CLASS` bitmap must reproduce the original per-character grammar
    /// predicates EXACTLY over the whole ASCII range — a one-bit table error would
    /// silently widen or narrow IRI acceptance, which the W3C suite might not pinpoint.
    #[test]
    fn class_table_matches_scalar_predicates() {
        for b in 0u8..128 {
            let c = b as char;
            let cls = CLASS[b as usize];
            assert_eq!(
                cls & UNRESERVED != 0,
                c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '~'),
                "UNRESERVED mismatch at {b:#04X}"
            );
            assert_eq!(
                cls & SUB_DELIMS != 0,
                matches!(
                    c,
                    '!' | '$' | '&' | '\'' | '(' | ')' | '*' | '+' | ',' | ';' | '='
                ),
                "SUB_DELIMS mismatch at {b:#04X}"
            );
            assert_eq!(cls & COLON != 0, c == ':', "COLON mismatch at {b:#04X}");
            assert_eq!(cls & AT != 0, c == '@', "AT mismatch at {b:#04X}");
            assert_eq!(cls & SLASH != 0, c == '/', "SLASH mismatch at {b:#04X}");
            assert_eq!(
                cls & QUESTION != 0,
                c == '?',
                "QUESTION mismatch at {b:#04X}"
            );
            assert_eq!(
                cls & SCHEME_TAIL != 0,
                c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'),
                "SCHEME_TAIL mismatch at {b:#04X}"
            );
        }
    }
}
