// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The **permissive RDF 1.2 ingestion protocol**: the neutral
//! event seam that an RDF *source* (a parser, a GTS reader, a frozen-dataset
//! replayer) uses to push a dataset *into* a *sink* (an IR builder, a serializer)
//! WITHOUT either side knowing the other's concrete types.
//!
//! This crate depends only on [`thin_rust_error`], which has no dependency. It is the contract
//! that both the IR engine (`purrdf-core`) and the GTS container (`purrdf-gts`)
//! depend ON — so a
//! pure parse→serialize path that touches only these traits stays under the
//! workspace `MIT OR Apache-2.0 OR MulanPSL-2.0` license. Its value types ([`EventTerm`],
//! [`EventQuad`], …) are therefore **self-contained**:
//! it carries its OWN [`EventTermId`] term ids, not the engine's dataset-local
//! `TermId`.
//!
//! # The dual
//!
//! [`RdfEventSink`] is the INGESTION direction: an external, possibly out-of-order
//! event stream folds *into* something. Its dual lives in `purrdf-core` as
//! `RdfDatasetVisitor` — the infallible OUTPUT visitor that walks an *already-frozen*
//! dataset *out* as events. Ingestion is fallible (forward references, cancellation,
//! and unresolved-at-finish are all real outcomes); the output visitor is not.
//!
//! # Protocol semantics
//!
//! These are the rules a [`RdfEventSink`] implementer MUST honor and an
//! [`RdfEventSource`] MAY rely on:
//!
//! * **Forward references are allowed.** A [`quad`](RdfEventSink::quad) /
//!   [`reifier`](RdfEventSink::reifier) / [`annotation`](RdfEventSink::annotation)
//!   MAY reference an [`EventTermId`] whose [`term`](RdfEventSink::term) declaration
//!   has not yet arrived. References are resolved at [`finish`](RdfEventSink::finish),
//!   never eagerly. A source that happens to declare every term before referencing it
//!   advertises this via [`RdfEventSource::declares_before_reference`].
//! * **At most one declaration per id per drive.** An [`EventTermId`] is unique
//!   across the WHOLE drive: declaring the same id twice anywhere (in any scope, open
//!   or default) is an [`EventError::RedeclaredId`] — there is no last-writer-wins.
//! * **`EventTermId` is drive-global; `ScopeId` namespaces blank-node labels only.**
//!   The id space is global to one ingestion drive — every reference ([`EventQuad`],
//!   [`EventTriple`], `reifier`, `annotation`) carries a bare [`EventTermId`] that
//!   resolves against that single global space, so a buffered row never needs a scope
//!   to disambiguate which declaration it names. A [`ScopeId`] scopes blank-node
//!   *label* identity ONLY: the same blank label in two different scopes names two
//!   different nodes (mirroring per-segment blank scope in GTS), yet each still gets
//!   its own globally-unique [`EventTermId`]. [`close_scope`](RdfEventSink::close_scope)
//!   seals a scope so no NEW blank may be declared under it; already-declared ids stay
//!   referenceable by their global [`EventTermId`]. Declaring a blank under a sealed
//!   or never-opened scope is [`EventError::ClosedScope`].
//! * **Unresolved at finish is a hard error.** Any [`EventTermId`] still undeclared
//!   when [`finish`](RdfEventSink::finish) runs is [`EventError::Unresolved`] — never
//!   a silent drop or degraded fallback (no-optionality doctrine).
//! * **Cancellation must not freeze.** A sink MAY return
//!   [`ControlFlow::Break`] from any event to cancel
//!   the drive; the source stops immediately and the sink's partial state MUST NOT be
//!   frozen into a result.
//! * **Triple-term resolution is iterative.** Reified [`EventTriple`] terms may
//!   nest to any finite depth admitted by storage. Sinks detect cycles and use
//!   heap continuations rather than recursive machine-stack traversal.
//! * **Ill-typed literals are preserved, never auto-rejected.** A [`EventTerm::Literal`]
//!   with a malformed lexical form for its datatype is carried through and MAY be
//!   flagged downstream; the protocol never rejects it at ingestion.
//!
//! # Examples
//!
//! A tiny source driving one triple into a counting sink — neither side knows the
//! other's concrete type. Note the forward reference: the quad arrives BEFORE the
//! term declarations it names, which the protocol explicitly allows.
//!
//! ```rust
//! use core::ops::ControlFlow;
//!
//! use purrdf_events::{
//!     EventError, EventQuad, EventTerm, EventTermId, EventTriple, RdfEventSink,
//!     RdfEventSource, ScopeId,
//! };
//!
//! /// A sink that just counts what it receives.
//! #[derive(Default)]
//! struct CountingSink {
//!     terms: usize,
//!     quads: usize,
//!     finished: bool,
//! }
//!
//! impl RdfEventSink for CountingSink {
//!     fn term(
//!         &mut self,
//!         _id: EventTermId,
//!         _term: EventTerm<'_>,
//!     ) -> Result<ControlFlow<()>, EventError> {
//!         self.terms += 1;
//!         Ok(ControlFlow::Continue(()))
//!     }
//!
//!     fn quad(&mut self, _q: EventQuad) -> Result<ControlFlow<()>, EventError> {
//!         self.quads += 1;
//!         Ok(ControlFlow::Continue(()))
//!     }
//!
//!     fn reifier(
//!         &mut self,
//!         _reifier: EventTermId,
//!         _triple: EventTriple,
//!     ) -> Result<ControlFlow<()>, EventError> {
//!         Ok(ControlFlow::Continue(()))
//!     }
//!
//!     fn annotation(
//!         &mut self,
//!         _reifier: EventTermId,
//!         _p: EventTermId,
//!         _o: EventTermId,
//!     ) -> Result<ControlFlow<()>, EventError> {
//!         Ok(ControlFlow::Continue(()))
//!     }
//!
//!     fn open_scope(&mut self) -> Result<ScopeId, EventError> {
//!         Ok(ScopeId::DEFAULT)
//!     }
//!
//!     fn close_scope(&mut self, _scope: ScopeId) -> Result<ControlFlow<()>, EventError> {
//!         Ok(ControlFlow::Continue(()))
//!     }
//!
//!     fn finish(&mut self) -> Result<(), EventError> {
//!         self.finished = true;
//!         Ok(())
//!     }
//! }
//!
//! /// A source replaying one hard-coded triple.
//! struct OneTriple;
//!
//! impl RdfEventSource for OneTriple {
//!     fn drive<S: RdfEventSink + ?Sized>(&self, sink: &mut S) -> Result<(), EventError> {
//!         let (s, p, o) = (EventTermId(0), EventTermId(1), EventTermId(2));
//!         // Forward reference: the quad may precede its term declarations.
//!         if sink.quad(EventQuad { s, p, o, g: None })? == ControlFlow::Break(()) {
//!             return Ok(());
//!         }
//!         sink.term(s, EventTerm::Iri("http://example.org/alice"))?;
//!         sink.term(p, EventTerm::Iri("http://example.org/knows"))?;
//!         sink.term(o, EventTerm::Iri("http://example.org/bob"))?;
//!         sink.finish()
//!     }
//! }
//!
//! let mut sink = CountingSink::default();
//! OneTriple.drive(&mut sink)?;
//! assert_eq!(sink.terms, 3);
//! assert_eq!(sink.quads, 1);
//! assert!(sink.finished);
//! # Ok::<(), purrdf_events::EventError>(())
//! ```
//!
//! Optimization guide: <https://blackcat-informatics.github.io/purrdf/guides/crates/rdf-events.html>
#![doc(
    html_logo_url = "https://raw.githubusercontent.com/Blackcat-Informatics/purrdf/main/docs/purrdf-logo.svg"
)]
#![doc(
    html_favicon_url = "https://raw.githubusercontent.com/Blackcat-Informatics/purrdf/main/docs/purrdf-logo.svg"
)]
#![forbid(unsafe_code)]

use core::ops::ControlFlow;

/// Legacy structural nesting limit, retained for source compatibility.
///
/// Native term storage and event resolution use iterative traversal and do not
/// enforce this value. Separate document-format policies may still use it.
pub const MAX_TERM_NESTING_DEPTH: usize = 16;

/// What a sink answers to let the drive go on: the answer of every event a sink
/// accepts without cancelling, and so the default of every optional event it
/// ignores.
pub const CONTINUE: Result<ControlFlow<()>, EventError> = Ok(ControlFlow::Continue(()));

/// A **blank-node label namespace**, local to one ingestion drive. A [`ScopeId`]
/// does NOT scope [`EventTermId`]s (those are drive-global); it scopes blank-node
/// *label* identity ONLY, so the same blank label in different scopes names different
/// nodes. The default scope is [`ScopeId::DEFAULT`]; a source opens further scopes
/// (e.g. one per GTS segment) via [`RdfEventSink::open_scope`] and seals them with
/// [`RdfEventSink::close_scope`] (after which no new blank may be declared under
/// that scope, though already-declared ids remain referenceable globally).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct ScopeId(pub u32);

impl ScopeId {
    /// The default/global scope, always open from the start of a drive.
    pub const DEFAULT: Self = Self(0);
}

impl Default for ScopeId {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// A **protocol-local, drive-global** term id. Ids are minted by the *source* and are
/// meaningful within one ingestion drive, where they form a SINGLE global id space:
/// every reference carries a bare `EventTermId` that resolves against that one space
/// regardless of scope (a [`ScopeId`] namespaces blank-node *labels* only, never the
/// id space). Ids MAY be forward-referenced (used by a quad before their
/// [`term`](RdfEventSink::term) declaration arrives) and are resolved to the sink's
/// own identity at [`finish`](RdfEventSink::finish). Each id may be declared at most
/// once per drive — redeclaring it anywhere is [`EventError::RedeclaredId`].
///
/// This is deliberately NOT the IR engine's dataset-local `TermId`: the protocol owns
/// its own id space so neither side leaks identity into the other.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct EventTermId(pub u64);

/// RDF 1.2 base direction for directional language-tagged literals.
///
/// The stack's one direction type: it lives in this protocol crate, the lowest
/// layer that carries a direction, and every layer above names it —
/// `purrdf_cdt::TextDirection` and `purrdf-core`'s `RdfTextDirection` are this
/// type — so an event's direction enters the IR, and leaves it again, as is.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum TextDirection {
    /// Left-to-right.
    Ltr,
    /// Right-to-left.
    Rtl,
}

impl TextDirection {
    /// The lowercase direction token (`"ltr"` or `"rtl"`) as it appears in
    /// concrete syntaxes (the `--ltr` / `--rtl` suffix after a language tag).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ltr => "ltr",
            Self::Rtl => "rtl",
        }
    }

    /// Read the RDF 1.2 base-direction token (`ltr` or `rtl`, the exact
    /// lowercase spelling RDF 1.2 Concepts §3.3 gives), or `None` for any
    /// other text.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use purrdf_events::TextDirection;
    ///
    /// assert_eq!(TextDirection::from_str_token("rtl"), Some(TextDirection::Rtl));
    /// assert_eq!(TextDirection::from_str_token("RTL"), None);
    /// assert_eq!(TextDirection::Ltr.as_str(), "ltr");
    /// ```
    #[must_use]
    pub fn from_str_token(token: &str) -> Option<Self> {
        match token {
            "ltr" => Some(Self::Ltr),
            "rtl" => Some(Self::Rtl),
            _ => None,
        }
    }
}

/// A **reified statement** — a triple (s, p, o) of [`EventTermId`]s, NOT a quad.
///
/// This is the RDF 1.2 quoted-triple payload: it carries no graph slot. Its
/// components are themselves [`EventTermId`]s, so a triple term MAY nest another
/// triple term in any position, with cycles refused during resolution.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct EventTriple {
    /// Subject term id.
    pub s: EventTermId,
    /// Predicate term id.
    pub p: EventTermId,
    /// Object term id.
    pub o: EventTermId,
}

/// The *value* of one declared term, borrowed for the duration of the
/// [`term`](RdfEventSink::term) call. Self-contained: an [`EventTerm::Literal`]
/// carries its datatype as a borrowed IRI string (by value), never an id.
///
/// # Examples
///
/// ```rust
/// use purrdf_events::{EventTerm, ScopeId};
///
/// let iri = EventTerm::Iri("http://example.org/alice");
/// assert_eq!(iri, EventTerm::Iri("http://example.org/alice"));
///
/// // A literal carries its expanded datatype IRI by value.
/// let name = EventTerm::Literal {
///     lexical: "Alice",
///     datatype: "http://www.w3.org/2001/XMLSchema#string",
///     language: None,
///     direction: None,
/// };
/// assert!(matches!(name, EventTerm::Literal { lexical: "Alice", .. }));
///
/// // The same blank label in different scopes names DIFFERENT nodes.
/// let b1 = EventTerm::Blank { label: "b0", scope: ScopeId(1) };
/// let b2 = EventTerm::Blank { label: "b0", scope: ScopeId(2) };
/// assert_ne!(b1, b2);
/// ```
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum EventTerm<'a> {
    /// An IRI, by its full string.
    Iri(&'a str),
    /// A blank node, identified by `(label, scope)`. The same label in different
    /// scopes names different nodes.
    Blank {
        /// The blank-node label (without the `_:` prefix).
        label: &'a str,
        /// The scope this blank node belongs to.
        scope: ScopeId,
    },
    /// A literal. The datatype is the **expanded IRI by value** (e.g.
    /// `http://www.w3.org/2001/XMLSchema#string`); an ill-typed lexical form is
    /// preserved verbatim, never rejected here.
    Literal {
        /// The lexical form, byte-for-byte as authored.
        lexical: &'a str,
        /// The datatype IRI, by value.
        datatype: &'a str,
        /// The (optional) language tag.
        language: Option<&'a str>,
        /// The (optional) RDF 1.2 base direction.
        direction: Option<TextDirection>,
    },
    /// A reified triple term (RDF 1.2 quoted triple).
    Triple(EventTriple),
}

/// One quad row: an (s, p, o) statement plus an optional graph name. `g == None`
/// names the default graph.
///
/// # Examples
///
/// ```rust
/// use purrdf_events::{EventQuad, EventTermId};
///
/// // A default-graph statement…
/// let q = EventQuad {
///     s: EventTermId(0),
///     p: EventTermId(1),
///     o: EventTermId(2),
///     g: None,
/// };
/// assert_eq!(q.g, None);
///
/// // …and the same statement in a named graph.
/// let named = EventQuad {
///     g: Some(EventTermId(3)),
///     ..q
/// };
/// assert_eq!(named.g, Some(EventTermId(3)));
/// ```
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct EventQuad {
    /// Subject term id.
    pub s: EventTermId,
    /// Predicate term id.
    pub p: EventTermId,
    /// Object term id.
    pub o: EventTermId,
    /// Optional graph-name term id; `None` is the default graph.
    pub g: Option<EventTermId>,
}

/// A droppable diagnostic source-location hint. A sink MAY ignore it entirely; it
/// exists only to carry parser positions through to downstream diagnostics.
///
/// Kept deliberately simple (byte offset + 1-based line/column). The whole hint is
/// optional: a source that has no position information simply never calls
/// [`RdfEventSink::location`].
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Default)]
pub struct SourceSpan {
    /// Byte offset from the start of the input.
    pub byte_offset: u64,
    /// 1-based line number.
    pub line: u64,
    /// 1-based column number.
    pub column: u32,
}

impl SourceSpan {
    /// A span at a byte offset with line/column position.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use purrdf_events::SourceSpan;
    ///
    /// let span = SourceSpan::new(42, 3, 7);
    /// assert_eq!(span.byte_offset, 42);
    /// assert_eq!(span.line, 3);
    /// assert_eq!(span.column, 7);
    /// ```
    pub fn new(byte_offset: u64, line: u64, column: u32) -> Self {
        Self {
            byte_offset,
            line,
            column,
        }
    }
}

/// An original producer failure retained across the object-safe event seam.
///
/// Clones share the same original cause. Equality identifies that shared cause,
/// without rendering it or assuming equality on arbitrary caller-owned errors.
#[derive(Clone, Debug)]
pub struct EventCause(std::sync::Arc<dyn thin_rust_error::NativeError>);

impl PartialEq for EventCause {
    fn eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for EventCause {}

/// The **concrete** ingestion error type. Deliberately not generic: the seam stays
/// object-safe and the error space is fixed by the protocol (see the module docs).
#[derive(Clone, PartialEq, Eq, Debug)]
#[non_exhaustive]
pub enum EventError {
    /// A sink refused a logical address before mutating its tables.
    Capacity {
        /// Stable identity supplied by the original storage space.
        space: &'static str,
        /// Exact requested count, including the refused addition.
        attempted: u128,
        /// Inclusive representable count in that space.
        limit: u128,
    },
    /// A concrete allocation layout cannot be represented by the host.
    StorageSizeOverflow,
    /// An admitted physical allocation was refused.
    StorageAllocationFailed,
    /// The sink's original storage admission refused the operation.
    StorageAdmissionFailed,
    /// A native diagnostic could not be formatted.
    StorageFormattingFailed,
    /// An [`EventTermId`] was declared more than once in one drive. Ids are
    /// drive-global, so a redeclaration anywhere — in any scope — is an error.
    RedeclaredId {
        /// The id that was redeclared.
        id: EventTermId,
        /// The scope the FIRST (winning) declaration was recorded under.
        scope: ScopeId,
    },
    /// A blank declaration named a scope that is not currently open — either it was
    /// sealed by [`close_scope`](RdfEventSink::close_scope) or it was never opened.
    ClosedScope {
        /// The closed (or never-opened) scope that was referenced.
        scope: ScopeId,
    },
    /// An [`EventTermId`] was referenced but never declared by the time
    /// [`finish`](RdfEventSink::finish) ran.
    Unresolved {
        /// The id that was never declared.
        id: EventTermId,
    },
    /// Legacy structural-depth refusal, retained for source compatibility.
    /// Native event resolution no longer emits this variant.
    NestingDepthExceeded {
        /// The id at which the depth bound was crossed.
        id: EventTermId,
    },
    /// A reified-triple term (directly or transitively) references its own id, so
    /// resolution re-enters an id already in progress. Distinct from
    /// [`Unresolved`](Self::Unresolved) (a genuinely never-declared id) and from
    /// [`NestingDepthExceeded`](Self::NestingDepthExceeded) (a bounded but acyclic
    /// chain): a cycle is a structural error, not a missing declaration.
    CyclicTerm {
        /// The id at which the cycle was detected (the id already being resolved).
        id: EventTermId,
    },
    /// The drive-global identifier space is exhausted; no identifier is reused.
    IdSpaceExhausted,
    /// The sink cannot freeze a drive that already observed cancellation.
    Cancelled,
    /// A producer-specific native failure, retained without rendering it.
    Native(EventCause),
    /// Any other protocol failure, carried as a message (e.g. a sink-specific freeze
    /// failure surfaced through the seam).
    Message(String),
}

impl thin_rust_error::StructuredError for EventError {
    thin_rust_error::error_visit! {
        Capacity { space, attempted, limit } => "event-capacity" {
            "space" => Code(space),
            "attempted" => Unsigned(*attempted),
            "limit" => Unsigned(*limit),
        },
        Cancelled => "event-cancelled" {},
        Native(cause) => "event-native" { "cause" => Cause(cause.0.as_ref()) },
        StorageSizeOverflow => "event-storage-size-overflow" {},
        StorageAllocationFailed => "event-storage-allocation-failed" {},
        StorageAdmissionFailed => "event-storage-admission-failed" {},
        StorageFormattingFailed => "event-storage-formatting-failed" {},
        RedeclaredId { id, scope } => "event-redeclared-id" {
            "id" => Unsigned(u128::from(id.0)),
            "scope" => Unsigned(u128::from(scope.0)),
        },
        ClosedScope { scope } => "event-closed-scope" {
            "scope" => Unsigned(u128::from(scope.0)),
        },
        Unresolved { id } => "event-unresolved" {
            "id" => Unsigned(u128::from(id.0)),
        },
        NestingDepthExceeded { id } => "event-nesting-depth-exceeded" {
            "id" => Unsigned(u128::from(id.0)),
        },
        CyclicTerm { id } => "event-cyclic-term" {
            "id" => Unsigned(u128::from(id.0)),
        },
        IdSpaceExhausted => "event-id-space-exhausted" {},
        Message(message) => "event-message" {
            "message" => Message(message),
        },
    }
}

impl EventError {
    /// Construct a generic message error.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use purrdf_events::EventError;
    ///
    /// let err = EventError::message("sink refused to freeze");
    /// assert_eq!(err.to_string(), "sink refused to freeze");
    /// assert_eq!(err, EventError::Message("sink refused to freeze".to_owned()));
    /// ```
    pub fn message(msg: impl Into<String>) -> Self {
        Self::Message(msg.into())
    }

    /// Retain a producer's complete original cause through the event protocol.
    /// Construction and inspection do not invoke its human presentation.
    pub fn native(cause: impl thin_rust_error::NativeError + 'static) -> Self {
        Self::Native(EventCause(std::sync::Arc::new(cause)))
    }
}

impl core::fmt::Display for EventError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Capacity {
                space,
                attempted,
                limit,
            } => write!(
                f,
                "event sink {space} capacity exhausted: attempted {attempted}, limit {limit}"
            ),
            Self::StorageSizeOverflow => f.write_str("event sink allocation layout overflow"),
            Self::StorageAllocationFailed => f.write_str("event sink allocation failed"),
            Self::StorageAdmissionFailed => f.write_str("event sink storage admission refused"),
            Self::StorageFormattingFailed => f.write_str("event sink diagnostic formatting failed"),
            Self::RedeclaredId { id, scope } => {
                write!(f, "event term id {} redeclared in scope {}", id.0, scope.0)
            }
            Self::ClosedScope { scope } => {
                write!(f, "reference to closed scope {}", scope.0)
            }
            Self::Unresolved { id } => {
                write!(f, "event term id {} referenced but never declared", id.0)
            }
            Self::NestingDepthExceeded { id } => write!(
                f,
                "triple-term nesting depth limit ({MAX_TERM_NESTING_DEPTH}) exceeded resolving event term id {}",
                id.0
            ),
            Self::CyclicTerm { id } => write!(
                f,
                "cyclic triple term: event term id {} (directly or transitively) references itself",
                id.0
            ),
            Self::IdSpaceExhausted => f.write_str("event term identifier space exhausted"),
            Self::Cancelled => {
                f.write_str("finish called after a cancelled (ControlFlow::Break) drive")
            }
            Self::Native(cause) => core::fmt::Display::fmt(cause.0.as_ref(), f),
            Self::Message(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for EventError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Native(cause) => Some(cause.0.as_ref()),
            _ => None,
        }
    }
}

/// The permissive ingestion **sink**: a receiver of an RDF 1.2 event stream that an
/// arbitrary [`RdfEventSource`] drives *into* it.
///
/// # Object safety
///
/// This trait is **object-safe**: it has no generic methods and uses the concrete
/// [`EventError`], so a `&mut dyn RdfEventSink` is a first-class value (used by the
/// erased [`RdfEventSource::drive_erased`] path and by registries that store sinks
/// behind a `dyn`). The compile-time guard below fails the build if object safety
/// ever regresses.
///
/// # Defaults
///
/// Every method has a default so a sink implements only what it cares about: the
/// droppable hints ([`prefix`](Self::prefix) / [`base`](Self::base) /
/// [`location`](Self::location)) default to a no-op `Continue`, and
/// [`quads`](Self::quads) defaults to looping over [`quad`](Self::quad) honoring
/// [`ControlFlow::Break`].
///
/// # Examples
///
/// A minimal counting sink (only the required methods implemented), exercised both
/// through the default [`quads`](Self::quads) batching and behind `&mut dyn`:
///
/// ```rust
/// use core::ops::ControlFlow;
///
/// use purrdf_events::{
///     EventError, EventQuad, EventTerm, EventTermId, EventTriple, RdfEventSink, ScopeId,
/// };
///
/// #[derive(Default)]
/// struct CountingSink {
///     quads: usize,
/// }
///
/// impl RdfEventSink for CountingSink {
///     fn term(
///         &mut self,
///         _id: EventTermId,
///         _term: EventTerm<'_>,
///     ) -> Result<ControlFlow<()>, EventError> {
///         Ok(ControlFlow::Continue(()))
///     }
///
///     fn quad(&mut self, _q: EventQuad) -> Result<ControlFlow<()>, EventError> {
///         self.quads += 1;
///         Ok(ControlFlow::Continue(()))
///     }
///
///     fn reifier(
///         &mut self,
///         _reifier: EventTermId,
///         _triple: EventTriple,
///     ) -> Result<ControlFlow<()>, EventError> {
///         Ok(ControlFlow::Continue(()))
///     }
///
///     fn annotation(
///         &mut self,
///         _reifier: EventTermId,
///         _p: EventTermId,
///         _o: EventTermId,
///     ) -> Result<ControlFlow<()>, EventError> {
///         Ok(ControlFlow::Continue(()))
///     }
///
///     fn open_scope(&mut self) -> Result<ScopeId, EventError> {
///         Ok(ScopeId::DEFAULT)
///     }
///
///     fn close_scope(&mut self, _scope: ScopeId) -> Result<ControlFlow<()>, EventError> {
///         Ok(ControlFlow::Continue(()))
///     }
///
///     fn finish(&mut self) -> Result<(), EventError> {
///         Ok(())
///     }
/// }
///
/// let mut sink = CountingSink::default();
/// let id = EventTermId(0);
/// let q = EventQuad { s: id, p: id, o: id, g: None };
///
/// // The default `quads` loops over `quad`.
/// assert_eq!(sink.quads(&[q, q, q])?, ControlFlow::Continue(()));
/// assert_eq!(sink.quads, 3);
///
/// // Object-safe: usable behind `&mut dyn RdfEventSink`.
/// let dynamic: &mut dyn RdfEventSink = &mut sink;
/// dynamic.term(id, EventTerm::Iri("http://example.org/s"))?;
/// dynamic.finish()?;
/// # Ok::<(), EventError>(())
/// ```
pub trait RdfEventSink {
    /// Declare a term and its value. [`EventTermId`]s are drive-global, so the same id
    /// MUST NOT be declared twice anywhere in one drive (→
    /// [`EventError::RedeclaredId`]). A blank-node declaration's [`ScopeId`] must be
    /// currently open (→ [`EventError::ClosedScope`] otherwise). Declarations MAY
    /// arrive after the quads that reference them (forward references).
    fn term(&mut self, id: EventTermId, term: EventTerm<'_>)
    -> Result<ControlFlow<()>, EventError>;

    /// A quad row. Any of its positions MAY be a not-yet-declared [`EventTermId`]
    /// (resolved at [`finish`](Self::finish)).
    fn quad(&mut self, q: EventQuad) -> Result<ControlFlow<()>, EventError>;

    /// A batch of quad rows. Defaults to looping over [`quad`](Self::quad), stopping
    /// early (and reporting [`ControlFlow::Break`]) if any quad cancels.
    fn quads(&mut self, qs: &[EventQuad]) -> Result<ControlFlow<()>, EventError> {
        for &q in qs {
            if self.quad(q)? == ControlFlow::Break(()) {
                return Ok(ControlFlow::Break(()));
            }
        }
        CONTINUE
    }

    /// Bind a `reifier` resource to a reified `triple` term (C0.4: many reifiers MAY
    /// bind one triple). Both the reifier id and the triple's component ids MAY be
    /// forward references.
    fn reifier(
        &mut self,
        reifier: EventTermId,
        triple: EventTriple,
    ) -> Result<ControlFlow<()>, EventError>;

    /// A `(reifier, predicate, object)` statement annotation. All three ids MAY be
    /// forward references.
    fn annotation(
        &mut self,
        reifier: EventTermId,
        p: EventTermId,
        o: EventTermId,
    ) -> Result<ControlFlow<()>, EventError>;

    /// Like [`reifier`](Self::reifier) but carries the named graph the reifier
    /// declaration was asserted in (`None` = default graph). Defaults to ignoring the
    /// graph and delegating to [`reifier`](Self::reifier) — additive, so an existing
    /// sink that has no notion of graph-scoped reification needs no changes. A sink
    /// that DOES need the graph dimension (e.g. one replaying a dataset that reifies
    /// the SAME base triple differently in two named graphs) overrides this instead of
    /// [`reifier`](Self::reifier).
    fn reifier_in_graph(
        &mut self,
        reifier: EventTermId,
        triple: EventTriple,
        g: Option<EventTermId>,
    ) -> Result<ControlFlow<()>, EventError> {
        let _ = g;
        self.reifier(reifier, triple)
    }

    /// Like [`annotation`](Self::annotation) but carries the named graph the
    /// annotation was asserted in (`None` = default graph). See
    /// [`reifier_in_graph`](Self::reifier_in_graph).
    fn annotation_in_graph(
        &mut self,
        reifier: EventTermId,
        p: EventTermId,
        o: EventTermId,
        g: Option<EventTermId>,
    ) -> Result<ControlFlow<()>, EventError> {
        let _ = g;
        self.annotation(reifier, p, o)
    }

    /// A named graph the source carries whether or not any row names it — a TriG
    /// `<g> { }`, a JSON-LD `{"@id": g, "@graph": []}`. The id MAY be a forward
    /// reference. Defaults to ignoring the declaration — additive, like
    /// [`reifier_in_graph`](Self::reifier_in_graph), so a sink with no notion of an
    /// empty graph needs no changes; a sink that builds a dataset overrides it so a
    /// graph declared with no row survives the replay.
    fn named_graph(&mut self, graph: EventTermId) -> Result<ControlFlow<()>, EventError> {
        let _ = graph;
        CONTINUE
    }

    /// Open a fresh blank-node label namespace, returning its [`ScopeId`]. Blank-node
    /// *label* identity is namespaced per scope (see [`close_scope`](Self::close_scope));
    /// the drive-global [`EventTermId`] space is unaffected.
    fn open_scope(&mut self) -> Result<ScopeId, EventError>;

    /// Seal a scope: no NEW blank may be declared under it afterwards (→
    /// [`EventError::ClosedScope`]). Already-declared ids remain referenceable by
    /// their drive-global [`EventTermId`]. Closing [`ScopeId::DEFAULT`], a scope that
    /// was never opened, or an already-closed scope is itself an
    /// [`EventError::ClosedScope`] — `close_scope` is a real lifecycle op, not a
    /// silent no-op.
    fn close_scope(&mut self, scope: ScopeId) -> Result<ControlFlow<()>, EventError>;

    /// Droppable hint: a namespace prefix mapping (`prefix:` → IRI). Defaults to a
    /// no-op; carrying it is optional.
    fn prefix(&mut self, prefix: &str, iri: &str) -> Result<ControlFlow<()>, EventError> {
        let _ = (prefix, iri);
        CONTINUE
    }

    /// Droppable hint: the document base IRI. Defaults to a no-op.
    fn base(&mut self, iri: &str) -> Result<ControlFlow<()>, EventError> {
        let _ = iri;
        CONTINUE
    }

    /// Droppable hint: a source-location span for the next event. Defaults to a
    /// no-op.
    fn location(&mut self, span: SourceSpan) -> Result<ControlFlow<()>, EventError> {
        let _ = span;
        CONTINUE
    }

    /// Resolve every forward reference and finalize. Any [`EventTermId`] still
    /// undeclared here is [`EventError::Unresolved`] (hard fail, no silent drop).
    ///
    /// Takes `&mut self` (not `self`) so the trait stays object-safe — a `&mut dyn
    /// RdfEventSink` can be finished. A sink that produces an owned result exposes it
    /// through its own concrete API after `finish` returns `Ok`.
    fn finish(&mut self) -> Result<(), EventError>;
}

// Object-safety guard: this fails to compile if `RdfEventSink` ever gains a
// generic method, a `self`-by-value method, or an associated-type-bound that breaks
// `&mut dyn RdfEventSink`. It is the load-bearing P6 invariant.
const _: fn(&mut dyn RdfEventSink) = |_| {};

/// The permissive ingestion **source**: something that can drive an RDF 1.2 event
/// stream into any [`RdfEventSink`].
///
/// # Examples
///
/// A source replaying a fixed stream (the sink boilerplate is elided — see
/// [`RdfEventSink`] for a full implementation):
///
/// ```rust
/// use core::ops::ControlFlow;
///
/// use purrdf_events::{
///     EventError, EventQuad, EventTerm, EventTermId, EventTriple, RdfEventSink,
///     RdfEventSource, ScopeId,
/// };
///
/// struct TwoQuads;
///
/// impl RdfEventSource for TwoQuads {
///     fn drive<S: RdfEventSink + ?Sized>(&self, sink: &mut S) -> Result<(), EventError> {
///         let id = EventTermId(0);
///         sink.term(id, EventTerm::Iri("http://example.org/n"))?;
///         let q = EventQuad { s: id, p: id, o: id, g: None };
///         sink.quads(&[q, q])?;
///         sink.finish()
///     }
///
///     // This source always declares a term before referencing it, so a sink may
///     // skip its forward-reference buffering.
///     fn declares_before_reference(&self) -> bool {
///         true
///     }
/// }
///
/// # #[derive(Default)]
/// # struct CountingSink {
/// #     quads: usize,
/// # }
/// # impl RdfEventSink for CountingSink {
/// #     fn term(
/// #         &mut self,
/// #         _id: EventTermId,
/// #         _term: EventTerm<'_>,
/// #     ) -> Result<ControlFlow<()>, EventError> {
/// #         Ok(ControlFlow::Continue(()))
/// #     }
/// #     fn quad(&mut self, _q: EventQuad) -> Result<ControlFlow<()>, EventError> {
/// #         self.quads += 1;
/// #         Ok(ControlFlow::Continue(()))
/// #     }
/// #     fn reifier(
/// #         &mut self,
/// #         _reifier: EventTermId,
/// #         _triple: EventTriple,
/// #     ) -> Result<ControlFlow<()>, EventError> {
/// #         Ok(ControlFlow::Continue(()))
/// #     }
/// #     fn annotation(
/// #         &mut self,
/// #         _reifier: EventTermId,
/// #         _p: EventTermId,
/// #         _o: EventTermId,
/// #     ) -> Result<ControlFlow<()>, EventError> {
/// #         Ok(ControlFlow::Continue(()))
/// #     }
/// #     fn open_scope(&mut self) -> Result<ScopeId, EventError> {
/// #         Ok(ScopeId::DEFAULT)
/// #     }
/// #     fn close_scope(&mut self, _scope: ScopeId) -> Result<ControlFlow<()>, EventError> {
/// #         Ok(ControlFlow::Continue(()))
/// #     }
/// #     fn finish(&mut self) -> Result<(), EventError> {
/// #         Ok(())
/// #     }
/// # }
/// let mut sink = CountingSink::default();
/// TwoQuads.drive(&mut sink)?;
/// assert_eq!(sink.quads, 2);
/// assert!(TwoQuads.declares_before_reference());
///
/// // The erased entry point defaults to `drive`.
/// let mut erased_sink = CountingSink::default();
/// TwoQuads.drive_erased(&mut erased_sink)?;
/// assert_eq!(erased_sink.quads, 2);
/// # Ok::<(), EventError>(())
/// ```
pub trait RdfEventSource {
    /// Drive the full event stream into `sink`. The `?Sized` bound lets this take
    /// either a concrete sink (zero-cost, monomorphized) or a `dyn RdfEventSink`.
    ///
    /// A source MUST stop immediately if any event returns
    /// [`ControlFlow::Break`], and MUST call
    /// [`finish`](RdfEventSink::finish) exactly once at the end of a non-cancelled
    /// drive.
    fn drive<S: RdfEventSink + ?Sized>(&self, sink: &mut S) -> Result<(), EventError>;

    /// Drive into a type-erased sink. Defaults to [`drive`](Self::drive) (which
    /// already accepts `?Sized`), provided as a named entry point for registries that
    /// only hold a `&mut dyn RdfEventSink`.
    fn drive_erased(&self, sink: &mut dyn RdfEventSink) -> Result<(), EventError> {
        self.drive(sink)
    }

    /// Capability hint: does this source declare every term BEFORE any reference to
    /// it? A sink MAY use this to skip its forward-reference buffering. Defaults to
    /// `false` (assume forward references are possible).
    fn declares_before_reference(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logical_source_spans_are_exact_above_u32_and_binary64() {
        let span = SourceSpan::new((1 << 53) + 1, (1 << 32) + 1, u32::MAX);
        assert_eq!(span.byte_offset, 9_007_199_254_740_993);
        assert_eq!(span.line, 4_294_967_297);
        assert_eq!(span.column, u32::MAX);
        assert_eq!(EventTermId((1 << 53) + 1).0, span.byte_offset);
    }

    /// Only the exact lowercase tokens name a direction; a case variant, a
    /// padded token and the empty string are refused.
    #[test]
    fn only_the_exact_lowercase_tokens_read_as_a_direction() {
        assert_eq!(
            TextDirection::from_str_token("ltr"),
            Some(TextDirection::Ltr)
        );
        assert_eq!(
            TextDirection::from_str_token("rtl"),
            Some(TextDirection::Rtl)
        );
        for refused in ["LTR", "Rtl", " ltr", "rtl ", "", "auto", "--ltr"] {
            assert_eq!(TextDirection::from_str_token(refused), None, "{refused:?}");
        }
    }

    /// A trivial in-memory sink used to exercise the default methods and the
    /// object-safe path within this dependency-free crate.
    #[derive(Default)]
    struct CountingSink {
        terms: usize,
        quads: usize,
        reifiers: usize,
        annotations: usize,
        next_scope: u32,
        finished: bool,
        break_after_quads: Option<usize>,
    }

    impl RdfEventSink for CountingSink {
        fn term(
            &mut self,
            _id: EventTermId,
            _term: EventTerm<'_>,
        ) -> Result<ControlFlow<()>, EventError> {
            self.terms += 1;
            Ok(ControlFlow::Continue(()))
        }

        fn quad(&mut self, _q: EventQuad) -> Result<ControlFlow<()>, EventError> {
            self.quads += 1;
            if let Some(limit) = self.break_after_quads
                && self.quads >= limit
            {
                return Ok(ControlFlow::Break(()));
            }
            Ok(ControlFlow::Continue(()))
        }

        fn reifier(
            &mut self,
            _reifier: EventTermId,
            _triple: EventTriple,
        ) -> Result<ControlFlow<()>, EventError> {
            self.reifiers += 1;
            Ok(ControlFlow::Continue(()))
        }

        fn annotation(
            &mut self,
            _reifier: EventTermId,
            _p: EventTermId,
            _o: EventTermId,
        ) -> Result<ControlFlow<()>, EventError> {
            self.annotations += 1;
            Ok(ControlFlow::Continue(()))
        }

        fn open_scope(&mut self) -> Result<ScopeId, EventError> {
            self.next_scope += 1;
            Ok(ScopeId(self.next_scope))
        }

        fn close_scope(&mut self, _scope: ScopeId) -> Result<ControlFlow<()>, EventError> {
            Ok(ControlFlow::Continue(()))
        }

        fn finish(&mut self) -> Result<(), EventError> {
            self.finished = true;
            Ok(())
        }
    }

    #[test]
    fn default_quads_loops_and_honors_break() {
        let mut sink = CountingSink {
            break_after_quads: Some(2),
            ..CountingSink::default()
        };
        let id = EventTermId(0);
        let q = EventQuad {
            s: id,
            p: id,
            o: id,
            g: None,
        };
        let flow = sink.quads(&[q, q, q, q]).expect("quads ok");
        assert_eq!(flow, ControlFlow::Break(()));
        assert_eq!(sink.quads, 2, "stopped at the break, did not run all four");
    }

    #[test]
    fn droppable_hints_default_to_noop_continue() {
        let mut sink = CountingSink::default();
        assert_eq!(
            sink.prefix("ex", "http://example.org/").unwrap(),
            ControlFlow::Continue(())
        );
        assert_eq!(
            sink.base("http://example.org/").unwrap(),
            ControlFlow::Continue(())
        );
        assert_eq!(
            sink.location(SourceSpan::new(0, 1, 1)).unwrap(),
            ControlFlow::Continue(())
        );
    }

    #[test]
    fn sink_is_usable_as_dyn() {
        // The object-safety guard proves this at compile time; this exercises it.
        let mut sink = CountingSink::default();
        let dynamic: &mut dyn RdfEventSink = &mut sink;
        let _ = dynamic
            .term(EventTermId(0), EventTerm::Iri("http://example.org/s"))
            .expect("term");
        dynamic.finish().expect("finish");
        assert!(sink.finished);
        assert_eq!(sink.terms, 1);
    }

    #[test]
    fn error_display_is_descriptive() {
        let cases = [
            EventError::IdSpaceExhausted,
            EventError::RedeclaredId {
                id: EventTermId(3),
                scope: ScopeId(1),
            },
            EventError::ClosedScope { scope: ScopeId(2) },
            EventError::Unresolved { id: EventTermId(7) },
            EventError::NestingDepthExceeded { id: EventTermId(9) },
            EventError::CyclicTerm {
                id: EventTermId(11),
            },
            EventError::message("boom"),
        ];
        for case in cases {
            assert_ne!(case.to_string(), "");
        }
        // It really is a std::error::Error.
        fn assert_error<E: std::error::Error>(_: &E) {}
        assert_error(&EventError::message("x"));
    }
}
