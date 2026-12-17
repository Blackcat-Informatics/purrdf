// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The one execution-governance vocabulary shared by every PurRDF tier.
//!
//! A governor never changes the complete answer, only the outcome returned before that
//! answer is finished. A truncated query carries a certified interval: a lower bound, an
//! upper bound, or neither (with no rows exposed), plus a typed cause. That is what
//! distinguishes a resource ceiling from semantic optionality, and it is why the
//! vocabulary is a kernel type rather than a per-tier invention.
//!
//! The demand-paging tier ([`crate::ir::PagedQueryError`]) and the compute tier both
//! name these types, so a consumer writes exactly one budget renderer and one stop-cause
//! renderer. Adding a governed resource is a row in [`ResourceDimension`], not a new
//! taxonomy.
//!
//! Nothing here reads a clock, draws randomness, allocates a thread, or performs I/O. A
//! deadline arrives as a [`StopCause::Deadline`] *report* — this module names the outcome
//! and never measures it — so the module stays `wasm32-unknown-unknown` compatible. Who
//! took the measurement depends on the tier: a page provider reports its host's, while the
//! evaluation tier reports its own shipped `WallDeadline`, the single clock reader on the
//! governor path.

use std::ops::Index;

/// A caller-owned, latching stop request shared by preparation and execution.
///
/// Implementations must be cheap, independent of the data being processed, and
/// permanently return `true` after the first stop request. A signal changes no
/// complete answer or identity: an interrupted operation reports a typed stop
/// instead of claiming completion. The host owns any clock or cancellation bit;
/// this interface reads neither. `Send + Sync` permits sharing one signal across
/// the stages of an operation, including on WebAssembly without host syscalls.
pub trait StopSignal: Send + Sync + core::fmt::Debug {
    /// Whether the caller has requested cancellation. The request must latch.
    fn stopped(&self) -> bool;
}

/// Poll a caller signal; an explicitly ungoverned operation has no stop request.
#[inline]
pub fn is_stopped(stop: Option<&dyn StopSignal>) -> bool {
    stop.is_some_and(StopSignal::stopped)
}

/// Why an operation stopped before it could complete on its own terms.
///
/// Cancellation and a deadline are the same primitive — a host-supplied stop signal —
/// and differ only in which cause the host reports. Keeping them in one enum is what
/// lets the paging tier and the compute tier share a single renderer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StopCause {
    /// The caller or host cancelled the operation.
    Cancelled,
    /// A deadline expired, as measured by whoever owns the clock.
    ///
    /// **This crate never reads one** — see the module documentation — so a `Deadline`
    /// reaching the paging tier is always a provider reporting a host's measurement. The
    /// evaluation tier reports the same cause from its own shipped reader
    /// (`purrdf_sparql_eval::governor::WallDeadline`), which is where the one clock read
    /// on the governor path lives. The cause alone makes no determinism claim: an injected
    /// poll-count signal can be reproducible, while a wall deadline cannot because elapsed
    /// time is a property of the machine.
    Deadline,
}

impl purrdf_hash::error::StructuredError for StopCause {
    purrdf_hash::error_visit! {
        Cancelled => "stop-cancelled" {},
        Deadline => "stop-deadline" {},
    }
}

impl StopCause {
    /// A stable diagnostic label for this stop cause.
    ///
    /// These strings are shared with [`crate::ir::PageFaultKind::label`]; changing one
    /// changes the other's rendered diagnostics.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Cancelled => "cancelled",
            Self::Deadline => "deadline exceeded",
        }
    }
}

impl std::fmt::Display for StopCause {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

/// One governed resource.
///
/// Each dimension is charged at a documented, deterministic counting point, so the same
/// query over the same data with the same ceilings consumes exactly the same amount.
///
/// The set spans both governed tiers: the demand-paging tier bounds I/O ([`Pages`] and
/// [`Bytes`]), the evaluation tier bounds compute (everything else). They are two
/// projections of one vector, not two budget systems — see
/// [`PagedQueryLimits::to_resource_vector`](crate::ir::PagedQueryLimits::to_resource_vector).
///
/// [`Pages`]: ResourceDimension::Pages
/// [`Bytes`]: ResourceDimension::Bytes
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ResourceDimension {
    /// Abstract execution steps charged at the evaluator's counting points.
    Fuel,
    /// Units committed to the final **answer sequence**, after every modifier. This is an
    /// operational ceiling, never `LIMIT`: `LIMIT` is query semantics.
    ///
    /// What a unit is follows the query form's answer sequence, because that is what the
    /// caller receives: solution **rows** for `SELECT`, and output **statements** —
    /// ordinary triples plus RDF 1.2 reifier bindings and annotations — for the
    /// graph-producing forms, whose answer *is* a graph. Denominating a graph form in
    /// solution rows instead would bound the wrong quantity outright, since a single row
    /// can instantiate a whole `CONSTRUCT` template or pull in an entire concise bounded
    /// description.
    AnswerRows,
    /// Intermediate solution cells (`rows * columns`), which is what actually bounds
    /// allocation: a two-column and a forty-column bag of the same row count are a
    /// twentyfold different allocation.
    IntermediateCells,
    /// Bytes minted into a scratch arena by value-constructing operations, which grow
    /// independently of any row or cell count.
    ScratchBytes,
    /// Requests issued to a remote or federated endpoint.
    RemoteRequests,
    /// Nesting depth of user-defined function invocation.
    UdfDepth,
    /// Distinct pages a demand-paging operation may admit. Cached re-reads of an
    /// already-admitted page charge nothing further.
    Pages,
    /// Provider-reported byte charges of admitted pages.
    Bytes,
    /// Resident evaluator bytes simultaneously admitted by a native workspace.
    LiveBytes,
}

impl purrdf_hash::error::StructuredError for ResourceDimension {
    purrdf_hash::error_visit! {
        Fuel => "governor-fuel" {},
        AnswerRows => "governor-answer-rows" {},
        IntermediateCells => "governor-intermediate-cells" {},
        ScratchBytes => "governor-scratch-bytes" {},
        RemoteRequests => "governor-remote-requests" {},
        UdfDepth => "governor-udf-depth" {},
        Pages => "governor-pages" {},
        Bytes => "governor-bytes" {},
        LiveBytes => "governor-live-bytes" {},
    }
}

impl ResourceDimension {
    /// Every governed dimension, in declaration order. Iterate this rather than
    /// hand-listing variants, so a new dimension reaches every consumer.
    pub const ALL: &[Self] = &[
        Self::Fuel,
        Self::AnswerRows,
        Self::IntermediateCells,
        Self::ScratchBytes,
        Self::RemoteRequests,
        Self::UdfDepth,
        Self::Pages,
        Self::Bytes,
        Self::LiveBytes,
    ];

    /// The number of governed dimensions in this build, and the width of a
    /// [`ResourceVector`]. This is not a persisted-format or wire-contract width.
    pub const COUNT: usize = Self::ALL.len();

    /// A stable kebab-case label for this dimension.
    ///
    /// These strings are a pinned contract: a frozen conformance corpus records them as
    /// case discriminants, so a consumer may match on them. Renaming one is a breaking
    /// change to that corpus, not a cosmetic edit.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Fuel => "fuel",
            Self::AnswerRows => "answer-rows",
            Self::IntermediateCells => "intermediate-cells",
            Self::ScratchBytes => "scratch-bytes",
            Self::RemoteRequests => "remote-requests",
            Self::UdfDepth => "udf-depth",
            Self::Pages => "pages",
            Self::Bytes => "bytes",
            Self::LiveBytes => "live-bytes",
        }
    }

    /// The dense slot this dimension occupies in this build's [`Self::ALL`] order.
    ///
    /// Use it for local counters and vectors, never as a persisted or wire identity.
    /// Stable external identities use [`Self::label`] or an explicit host mapping.
    #[must_use]
    pub const fn index(self) -> usize {
        match self {
            Self::Fuel => 0,
            Self::AnswerRows => 1,
            Self::IntermediateCells => 2,
            Self::ScratchBytes => 3,
            Self::RemoteRequests => 4,
            Self::UdfDepth => 5,
            Self::Pages => 6,
            Self::Bytes => 7,
            Self::LiveBytes => 8,
        }
    }
}

impl std::fmt::Display for ResourceDimension {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

/// A fixed-width value keyed by [`ResourceDimension`], used both for ceilings and for
/// consumption.
///
/// `u64::MAX` in a slot means "no practical ceiling on this dimension". That is what
/// [`ResourceVector::is_bounded`] tests, and it is how an unbounded dimension costs an
/// ungoverned query nothing: the charge site short-circuits before touching a counter.
///
/// There is deliberately **no** `Default` implementation. A derived default would be
/// [`ResourceVector::ZERO`], which as a ceiling vector means "every governor trips
/// immediately" — a silent trap. Name [`ResourceVector::UNBOUNDED`] or
/// [`ResourceVector::ZERO`] explicitly at every construction site.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResourceVector([u64; ResourceDimension::COUNT]);

impl purrdf_hash::error::StructuredError for ResourceVector {
    fn visit<'error>(&'error self, visitor: &mut dyn purrdf_hash::error::ErrorVisitor<'error>) {
        visitor.variant("governor-resource-vector");
        for &dimension in ResourceDimension::ALL {
            visitor.value(
                Some(dimension.label()),
                purrdf_hash::error::ErrorValue::Unsigned(u128::from(self.get(dimension))),
            );
        }
    }
}

impl ResourceVector {
    /// Zero on every dimension. As a consumption vector this is "nothing spent yet"; as
    /// a ceiling vector it is a valid hard limit that admits no charged work at all.
    pub const ZERO: Self = Self([0; ResourceDimension::COUNT]);

    /// No practical ceiling on any dimension. Stop signals and genuine evaluation
    /// failures remain fully checked.
    pub const UNBOUNDED: Self = Self([u64::MAX; ResourceDimension::COUNT]);

    /// The value recorded for `dimension`.
    #[must_use]
    pub const fn get(self, dimension: ResourceDimension) -> u64 {
        self.0[dimension.index()]
    }

    /// Overwrite the value recorded for `dimension`.
    pub const fn set(&mut self, dimension: ResourceDimension, value: u64) {
        self.0[dimension.index()] = value;
    }

    /// Return a copy with `dimension` set to `value`.
    #[must_use]
    pub const fn with(mut self, dimension: ResourceDimension, value: u64) -> Self {
        self.set(dimension, value);
        self
    }

    /// Add `amount` to `dimension`, saturating at `u64::MAX` rather than overflowing.
    ///
    /// Charging is the hot path and runs under `overflow-checks`, so it saturates: an
    /// arithmetic panic in a resource meter would convert an exhausted budget into a
    /// crash.
    pub const fn saturating_add_assign(&mut self, dimension: ResourceDimension, amount: u64) {
        let slot = &mut self.0[dimension.index()];
        *slot = slot.saturating_add(amount);
    }

    /// Raise `dimension` to `observed` when `observed` is larger.
    ///
    /// Peak-tracking dimensions — the intermediate-cell ceiling in particular — are
    /// compared against the maximum committed value of any single operator instance,
    /// not against a running sum.
    pub const fn max_assign(&mut self, dimension: ResourceDimension, observed: u64) {
        let slot = &mut self.0[dimension.index()];
        if observed > *slot {
            *slot = observed;
        }
    }

    /// Whether `dimension` carries a practical ceiling.
    #[must_use]
    pub const fn is_bounded(self, dimension: ResourceDimension) -> bool {
        self.get(dimension) != u64::MAX
    }

    /// Whether any dimension carries a practical ceiling.
    ///
    /// A vector for which this is `false` engages no charge site at all.
    #[must_use]
    pub const fn any_bounded(self) -> bool {
        let mut index = 0;
        while index < ResourceDimension::COUNT {
            if self.0[index] != u64::MAX {
                return true;
            }
            index += 1;
        }
        false
    }
}

impl Index<ResourceDimension> for ResourceVector {
    type Output = u64;

    fn index(&self, dimension: ResourceDimension) -> &Self::Output {
        &self.0[dimension.index()]
    }
}

/// The governor that stopped an operation.
///
/// [`TrippedGovernor::Budget`] is field-for-field the shape of
/// [`crate::ir::PagedQueryError::PageBudgetExceeded`], so a consumer writes exactly one
/// budget renderer for both tiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum TrippedGovernor {
    /// A resource ceiling was reached.
    Budget {
        /// The dimension whose ceiling was reached.
        dimension: ResourceDimension,
        /// The inclusive ceiling in force.
        limit: u64,
        /// Consumption charged before the refused work.
        consumed: u64,
    },
    /// A host-supplied stop signal fired.
    Stopped {
        /// Which stop signal fired.
        cause: StopCause,
    },
    /// A ceiling was refused at **admission**, before the operation was evaluated at all,
    /// because the planner's estimate for it already exceeded the ceiling.
    ///
    /// The distinct variant is the point. [`Self::Budget`] reports consumption that was
    /// actually charged; this one reports a number nothing consumed, because nothing ran.
    /// Folding the two together would put an estimate in the `consumed` slot of an
    /// evidence vector that every other dimension fills with measurements — a receipt
    /// that says a query spent what it was merely predicted to spend.
    ///
    /// A refusal never claims completeness: it is reported exactly as an exhausted budget
    /// is, carrying whatever the operation reached (which, having not started, is
    /// nothing). An over-estimate therefore costs a caller an answer they could have had;
    /// it can never cost them a wrong one.
    Refused {
        /// The dimension whose ceiling the estimate exceeded.
        dimension: ResourceDimension,
        /// The inclusive ceiling in force.
        limit: u64,
        /// The planner's estimate that exceeded it. **Not** a measurement.
        estimate: u64,
    },
}

impl purrdf_hash::error::StructuredError for TrippedGovernor {
    purrdf_hash::error_visit! {
        Budget { dimension, limit, consumed } => "governor-budget" {
            "dimension" => Record(dimension), "limit" => Unsigned(u128::from(*limit)),
            "consumed" => Unsigned(u128::from(*consumed)),
        },
        Stopped { cause } => "governor-stopped" { "cause" => Record(cause) },
        Refused { dimension, limit, estimate } => "governor-refused" {
            "dimension" => Record(dimension), "limit" => Unsigned(u128::from(*limit)),
            "estimate" => Unsigned(u128::from(*estimate)),
        },
    }
}

impl TrippedGovernor {
    /// The stable discriminant string for this governor.
    ///
    /// These strings are a pinned contract: a frozen conformance corpus records them as
    /// outcome discriminants and a consumer may match on them, so renaming one breaks
    /// that corpus. They are kebab-case and distinct from the prose of
    /// [`std::fmt::Display`].
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Budget { dimension, .. } => match dimension {
                ResourceDimension::Fuel => "fuel-exhausted",
                ResourceDimension::AnswerRows => "answer-cap-exhausted",
                ResourceDimension::IntermediateCells => "cardinality-exhausted",
                ResourceDimension::ScratchBytes => "scratch-exhausted",
                ResourceDimension::RemoteRequests => "remote-exhausted",
                ResourceDimension::UdfDepth => "udf-depth-exhausted",
                // These two spell the paged tier's own variant names
                // (`PagedQueryError::PageBudgetExceeded` / `ByteBudgetExceeded`), so a
                // consumer reading either tier sees one vocabulary.
                ResourceDimension::Pages => "page-budget-exceeded",
                ResourceDimension::Bytes => "byte-budget-exceeded",
                ResourceDimension::LiveBytes => "live-bytes-exhausted",
            },
            Self::Stopped { cause } => match cause {
                StopCause::Cancelled => "cancelled",
                StopCause::Deadline => "deadline-exceeded",
            },
            Self::Refused { dimension, .. } => match dimension {
                ResourceDimension::Fuel => "fuel-admission-refused",
                ResourceDimension::AnswerRows => "answer-cap-admission-refused",
                ResourceDimension::IntermediateCells => "cardinality-admission-refused",
                ResourceDimension::ScratchBytes => "scratch-admission-refused",
                ResourceDimension::RemoteRequests => "remote-admission-refused",
                ResourceDimension::UdfDepth => "udf-depth-admission-refused",
                ResourceDimension::Pages => "page-admission-refused",
                ResourceDimension::Bytes => "byte-admission-refused",
                ResourceDimension::LiveBytes => "live-bytes-admission-refused",
            },
        }
    }

    /// This governor's precedence rank, **lower winning**, when several are true at the
    /// same point.
    ///
    /// The order is a pinned contract, and it lives here rather than in a consumer so
    /// that every tier resolves a simultaneous trip identically. Highest priority first:
    ///
    /// 1. The stop signal, [`StopCause::Cancelled`] ahead of [`StopCause::Deadline`]. An
    ///    explicit cancellation is a decision; a deadline is an elapsed measurement.
    /// 2. Every [`Self::Refused`], in the dimension order below. An admission refusal is
    ///    decided **before** the first charge, so it is the earliest verdict any governor
    ///    can reach and it is the one that explains why nothing ran; only a stop signal
    ///    that was already firing outranks it, for exactly the reason it outranks a
    ///    ceiling. It cannot in practice be simultaneous with a [`Self::Budget`] trip,
    ///    since a refused operation charges nothing — the ranks are distinct so that the
    ///    order stays total whether or not that stays true.
    /// 3. [`ResourceDimension::IntermediateCells`] — the ceiling that defends against
    ///    unrecoverable allocation failure, reported ahead of ceilings whose breach is
    ///    merely expensive.
    /// 4. [`ResourceDimension::Fuel`].
    /// 5. [`ResourceDimension::AnswerRows`].
    /// 6. [`ResourceDimension::ScratchBytes`].
    /// 7. [`ResourceDimension::RemoteRequests`].
    /// 8. [`ResourceDimension::UdfDepth`].
    /// 9. The demand-paging tier's [`ResourceDimension::Pages`] and
    ///    [`ResourceDimension::Bytes`], which in practice surface as that tier's own typed
    ///    error before a compute-tier governor ever sees them, and are ranked here only so
    ///    the order is total.
    /// 10. The native workspace's [`ResourceDimension::LiveBytes`] ceiling.
    ///
    /// A genuine evaluation failure outranks **every** governor: reporting an exhausted
    /// budget for a query that in fact could not be answered would hand a caller a partial
    /// answer to a question that has none. That comparison is made where evaluation
    /// results are combined, not here, because this function's domain is
    /// [`TrippedGovernor`] alone.
    #[must_use]
    pub const fn precedence_rank(self) -> u8 {
        // This match is deliberately WILDCARD-FREE. `TrippedGovernor` is
        // `#[non_exhaustive]`, but that restricts only foreign crates: inside the defining
        // crate the compiler still demands every variant, so adding a governor without
        // giving it a rank is a build failure rather than a silent last place. Precedence
        // is a pinned contract, and a contract that can drift quietly is not one.
        match self {
            Self::Stopped { cause } => match cause {
                StopCause::Cancelled => 0,
                StopCause::Deadline => 1,
            },
            Self::Refused { dimension, .. } => 2 + Self::dimension_rank(dimension),
            Self::Budget { dimension, .. } => {
                2 + ResourceDimension::COUNT as u8 + Self::dimension_rank(dimension)
            }
        }
    }

    /// The offset of `dimension` within one governor kind's rank block.
    ///
    /// Written once and shared by [`Self::Refused`] and [`Self::Budget`] so the two blocks
    /// cannot drift into disagreeing about which ceiling matters most. Wildcard-free for
    /// the reason stated at [`Self::precedence_rank`].
    const fn dimension_rank(dimension: ResourceDimension) -> u8 {
        match dimension {
            ResourceDimension::IntermediateCells => 0,
            ResourceDimension::Fuel => 1,
            ResourceDimension::AnswerRows => 2,
            ResourceDimension::ScratchBytes => 3,
            ResourceDimension::RemoteRequests => 4,
            ResourceDimension::UdfDepth => 5,
            ResourceDimension::Pages => 6,
            ResourceDimension::Bytes => 7,
            ResourceDimension::LiveBytes => 8,
        }
    }
}

impl std::fmt::Display for TrippedGovernor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Budget {
                dimension,
                limit,
                consumed,
            } => write!(
                f,
                "{} budget exceeded: consumed {consumed}, limit {limit}",
                dimension.label()
            ),
            Self::Stopped { cause } => f.write_str(cause.label()),
            Self::Refused {
                dimension,
                limit,
                estimate,
            } => write!(
                f,
                "{} admission refused: estimated {estimate}, limit {limit}",
                dimension.label()
            ),
        }
    }
}

/// What a `SILENT` clause absorbed: the `SERVICE` endpoint or the `LOAD` source whose
/// invocation did not succeed.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum SilencedTarget {
    /// A `SERVICE SILENT` clause. `endpoint` is the service IRI, or — when a variable
    /// endpoint was bound to a term that is not an IRI — that term's N-Triples-like
    /// rendering.
    Service {
        /// The endpoint the invocation was addressed to.
        endpoint: String,
    },
    /// A `LOAD SILENT` operation.
    Load {
        /// The source IRI the operation named.
        iri: String,
    },
}

impl SilencedTarget {
    /// The endpoint or source IRI the target names.
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::Service { endpoint } => endpoint,
            Self::Load { iri } => iri,
        }
    }

    /// `"service"` or `"load"`.
    #[must_use]
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Service { .. } => "service",
            Self::Load { .. } => "load",
        }
    }
}

/// Why a silenced invocation did not succeed.
///
/// Every kind is a failure of the invocation itself. This engine's own governors — a
/// ceiling, a cancellation, a deadline — are never silenced and never appear here: they
/// stop the operation whether or not `SILENT` is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum SilencedKind {
    /// The request failed at the transport: unreachable, refused, timed out remotely.
    Transport,
    /// A response arrived but could not be decoded.
    Decode,
    /// The configured source has federation disabled.
    Disabled,
    /// No source was configured that reaches the endpoint or document.
    Unconfigured,
    /// A service catalog withheld a capability the invocation needed.
    Denied,
    /// The host refused the request by its own policy.
    HostDenied,
    /// A variable endpoint was bound to a term that is not an IRI.
    NotAnIri,
    /// The host's source answered with something that is not an answer to the request.
    Fault,
}

impl SilencedKind {
    /// A stable kebab-case label for rendering and bindings.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Transport => "transport",
            Self::Decode => "decode",
            Self::Disabled => "disabled",
            Self::Unconfigured => "unconfigured",
            Self::Denied => "denied",
            Self::HostDenied => "host-denied",
            Self::NotAnIri => "not-an-iri",
            Self::Fault => "fault",
        }
    }
}

/// One invocation a `SILENT` clause absorbed: a `SERVICE SILENT` that contributed the
/// single empty solution, or a `LOAD SILENT` that succeeded with nothing loaded.
///
/// The answer such an operation returns is the one the specification defines, and it is
/// indistinguishable from an endpoint that answered with nothing to add. This record is
/// where the difference is kept.
#[derive(Clone)]
#[non_exhaustive]
pub struct SilencedInvocation {
    /// The endpoint or source.
    pub target: SilencedTarget,
    /// Why the invocation did not succeed.
    pub kind: SilencedKind,
    /// The failure's own message, as the error would have rendered without `SILENT`.
    pub message: String,
    cause: Option<SilencedCause>,
}

#[derive(Clone)]
struct SilencedCause(crate::diagnostic::DiagnosticCause);

// The opaque owner is attached as a whole and does not participate in receipt
// invariants. The cause accessor promises no unwind safety for the erased error.
impl std::panic::UnwindSafe for SilencedCause {}
impl std::panic::RefUnwindSafe for SilencedCause {}

impl purrdf_hash::error::StructuredError for SilencedInvocation {
    purrdf_hash::error_visit! {
        @record self { target, kind, message, cause } => "governor-silenced-invocation" {
            "target" => Record(&self.target), "kind" => Code(self.kind.label()),
            "message" => Message(&self.message),
            "cause" => Value(self.native_cause().map_or(
                purrdf_hash::error::ErrorValue::Absent,
                |cause| purrdf_hash::error::ErrorValue::Cause(cause))),
        }
    }
}

impl purrdf_hash::error::StructuredError for SilencedTarget {
    purrdf_hash::error_visit! {
        Service { endpoint } => "silenced-service" { "endpoint" => Text(endpoint) },
        Load { iri } => "silenced-load" { "iri" => Iri(iri) },
    }
}

impl SilencedInvocation {
    /// A record of `target` failing with `kind`, described by `message`.
    #[must_use]
    pub const fn new(target: SilencedTarget, kind: SilencedKind, message: String) -> Self {
        Self {
            target,
            kind,
            message,
            cause: None,
        }
    }

    /// Retain the original native failure with its independent admission.
    /// The supplemental cause does not affect comparison, ordering, or hashing.
    #[must_use]
    pub fn with_native_cause(mut self, cause: crate::diagnostic::DiagnosticCause) -> Self {
        self.cause = Some(SilencedCause(cause));
        self
    }

    /// Borrow the original failure, when the producer retained one.
    #[must_use]
    pub fn native_cause(&self) -> Option<&(dyn purrdf_hash::error::NativeError + 'static)> {
        self.cause.as_ref().map(|SilencedCause(cause)| &***cause)
    }

    fn key(&self) -> (&SilencedTarget, SilencedKind, &str) {
        (&self.target, self.kind, &self.message)
    }
}

impl PartialEq for SilencedInvocation {
    fn eq(&self, other: &Self) -> bool {
        self.key() == other.key()
    }
}
impl Eq for SilencedInvocation {}

impl PartialOrd for SilencedInvocation {
    fn partial_cmp(&self, other: &Self) -> Option<core::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for SilencedInvocation {
    fn cmp(&self, other: &Self) -> core::cmp::Ordering {
        self.key().cmp(&other.key())
    }
}

impl core::hash::Hash for SilencedInvocation {
    fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
        self.target.hash(state);
        self.kind.hash(state);
        self.message.hash(state);
    }
}

#[expect(
    clippy::missing_fields_in_debug,
    reason = "preserve the receipt presentation without rendering its native cause"
)]
impl core::fmt::Debug for SilencedInvocation {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SilencedInvocation")
            .field("target", &self.target)
            .field("kind", &self.kind)
            .field("message", &self.message)
            .finish()
    }
}

/// Admission carried by an immutable receipt allocation. The provider decides
/// the concrete reservation type; receipts expose only the covered data.
pub trait EvidenceLease: std::fmt::Debug + Send + Sync {}
impl<T: std::fmt::Debug + Send + Sync> EvidenceLease for T {}

#[derive(Debug)]
struct SilencedPayload {
    records: Vec<SilencedInvocation>,
    _lease: Option<Box<dyn EvidenceLease>>,
}

/// Immutable invocation records. Ordinary evidence clones share both the
/// allocation and its admission; an empty receipt owns no heap allocation.
#[derive(Debug, Clone, Default)]
pub struct SilencedEvidence {
    payload: Option<crate::small::Shared<SilencedPayload>>,
}

impl purrdf_hash::error::StructuredError for SilencedEvidence {
    purrdf_hash::error_visit! {
        @record self { payload } => "governor-silenced-evidence" {
            "invocations" => List(self.iter().map(|value| purrdf_hash::error::ErrorValue::Record(value))),
        }
    }
}

/// Actual allocation failure while freezing immutable invocation evidence.
#[derive(Debug)]
pub enum SilencedEvidenceAllocationError {
    /// Native vector, string or concrete lease-box allocation refusal.
    Reserve(std::collections::TryReserveError),
    /// Immutable shared control allocation refusal.
    Shared(crate::small::SharedAllocError),
}
purrdf_lex::variant_from!(SilencedEvidenceAllocationError {
    Reserve(std::collections::TryReserveError),
    Shared(crate::small::SharedAllocError),
});
impl std::fmt::Display for SilencedEvidenceAllocationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Reserve(error) => error.fmt(f),
            Self::Shared(error) => error.fmt(f),
        }
    }
}
impl std::error::Error for SilencedEvidenceAllocationError {}

impl SilencedEvidence {
    /// Empty, allocation-free invocation evidence.
    #[must_use]
    pub const fn empty() -> Self {
        Self { payload: None }
    }

    /// Freeze records owned by a resident operation.
    #[must_use]
    pub fn resident(records: Vec<SilencedInvocation>) -> Self {
        if records.is_empty() {
            return Self::empty();
        }
        Self {
            payload: Some(
                crate::small::Shared::try_new(SilencedPayload {
                    records,
                    _lease: None,
                })
                .expect("resident invocation evidence allocation"),
            ),
        }
    }

    /// Freeze records under a previously admitted owner. The enclosing engine
    /// must admit the records, shared control and concrete lease box first.
    /// # Errors
    /// Returns the actual shared-control or concrete lease-box allocator refusal.
    pub fn admitted(
        records: Vec<SilencedInvocation>,
        lease: impl EvidenceLease + 'static,
    ) -> Result<Self, SilencedEvidenceAllocationError> {
        if records.is_empty() {
            return Ok(Self::empty());
        }
        let lease = crate::small::try_boxed(lease)?;
        Ok(Self {
            payload: Some(crate::small::Shared::try_new(SilencedPayload {
                records,
                _lease: Some(lease),
            })?),
        })
    }

    /// Shared allocation control layout, excluding records and concrete lease.
    #[must_use]
    pub const fn owner_bytes() -> usize {
        crate::small::Shared::<SilencedPayload>::allocation_layout().size()
    }

    /// Capacity of the covered record vector, for an admitted replacement.
    #[must_use]
    pub fn record_capacity(&self) -> usize {
        self.payload
            .as_ref()
            .map_or(0, |payload| payload.records.capacity())
    }

    /// Checked capacity of this receipt's shared allocation.
    #[must_use]
    pub fn retained_bytes(&self) -> Option<usize> {
        let Some(payload) = &self.payload else {
            return Some(0);
        };
        let mut bytes = Self::owner_bytes().checked_add(
            payload
                .records
                .capacity()
                .checked_mul(size_of::<SilencedInvocation>())?,
        )?;
        for invocation in &payload.records {
            let target = match &invocation.target {
                SilencedTarget::Service { endpoint } => endpoint,
                SilencedTarget::Load { iri } => iri,
            };
            bytes = bytes
                .checked_add(target.capacity())?
                .checked_add(invocation.message.capacity())?;
        }
        Some(bytes)
    }
}

impl std::ops::Deref for SilencedEvidence {
    type Target = [SilencedInvocation];
    fn deref(&self) -> &Self::Target {
        self.payload
            .as_ref()
            .map_or(&[], |payload| payload.records.as_slice())
    }
}

impl PartialEq for SilencedEvidence {
    fn eq(&self, other: &Self) -> bool {
        **self == **other
    }
}
impl Eq for SilencedEvidence {}

/// An operation's mutable invocation ledger. Published snapshots expose no
/// builder, mutable vector or admission replacement capability.
#[derive(Debug, Default)]
pub struct SilencedEvidenceBuilder {
    evidence: SilencedEvidence,
}

impl SilencedEvidenceBuilder {
    /// Allocation-free empty ledger.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            evidence: SilencedEvidence::empty(),
        }
    }

    /// Borrow a snapshot without copying any record allocation.
    #[must_use]
    pub fn snapshot(&self) -> SilencedEvidence {
        self.evidence.clone()
    }

    /// Checked replacement layout before insertion, including the concrete
    /// admission carrier. The current snapshot remains owned during growth.
    #[must_use]
    pub fn insertion_bytes<L>(&self, invocation: &SilencedInvocation) -> Option<usize> {
        let capacity = self
            .evidence
            .record_capacity()
            .max(self.evidence.len().checked_add(1)?);
        let mut bytes = capacity
            .checked_mul(size_of::<SilencedInvocation>())?
            .checked_add(SilencedEvidence::owner_bytes())?
            .checked_add(size_of::<L>())?;
        for record in self.evidence.iter().chain(std::iter::once(invocation)) {
            let target = match &record.target {
                SilencedTarget::Service { endpoint } => endpoint,
                SilencedTarget::Load { iri } => iri,
            };
            bytes = bytes
                .checked_add(target.capacity())?
                .checked_add(record.message.capacity())?;
        }
        Some(bytes)
    }

    /// Insert a record under a previously admitted replacement layout. Any
    /// snapshot already returned retains its original allocation and lease.
    ///
    /// # Errors
    /// Returns the actual failed record-vector or string-copy allocation, leaving
    /// the previous evidence intact.
    pub fn insert_admitted(
        &mut self,
        invocation: SilencedInvocation,
        lease: impl EvidenceLease + 'static,
    ) -> Result<(), SilencedEvidenceAllocationError> {
        let records = self.copy_insert(invocation)?;
        self.evidence = SilencedEvidence::admitted(records, lease)?;
        Ok(())
    }

    /// Insert into a resident ledger with the same ordered snapshot law.
    ///
    /// # Errors
    /// Returns an actual allocation refusal without changing the prior receipt.
    pub fn insert_resident(
        &mut self,
        invocation: SilencedInvocation,
    ) -> Result<(), SilencedEvidenceAllocationError> {
        let records = self.copy_insert(invocation)?;
        self.evidence = SilencedEvidence {
            payload: Some(crate::small::Shared::try_new(SilencedPayload {
                records,
                _lease: None,
            })?),
        };
        Ok(())
    }

    fn copy_insert(
        &self,
        invocation: SilencedInvocation,
    ) -> Result<Vec<SilencedInvocation>, std::collections::TryReserveError> {
        fn copy(text: &str) -> Result<String, std::collections::TryReserveError> {
            let mut owned = String::new();
            owned.try_reserve_exact(text.len())?;
            owned.push_str(text);
            Ok(owned)
        }
        let mut records = Vec::new();
        records.try_reserve_exact(
            self.evidence
                .len()
                .checked_add(1)
                .expect("record layout was checked before insertion"),
        )?;
        for record in self.evidence.iter() {
            let target = match &record.target {
                SilencedTarget::Service { endpoint } => SilencedTarget::Service {
                    endpoint: copy(endpoint)?,
                },
                SilencedTarget::Load { iri } => SilencedTarget::Load { iri: copy(iri)? },
            };
            records.push(SilencedInvocation {
                target,
                kind: record.kind,
                message: copy(&record.message)?,
                cause: record.cause.clone(),
            });
        }
        let ordinal = records.partition_point(|record| record <= &invocation);
        records.insert(ordinal, invocation);
        Ok(records)
    }
}

/// Numeric error records have a finite vocabulary. Every engine snapshot fits
/// inline and therefore needs no allocation, even after an operational refusal.
pub type ExpressionErrorEvidence =
    crate::SmallVec<[(purrdf_xsd::ErrorCode, u64); purrdf_xsd::ErrorCode::ALL.len()]>;

/// Deterministic evidence accumulated by one governed operation.
///
/// Evidence is returned on the complete path as well as the exhausted one: "completed,
/// cost N fuel, peak M cells" is how a consumer sizes a budget in the first place.
///
/// Consumption of `Fuel`, `AnswerRows`, and `IntermediateCells` is exact and
/// deterministic in the same sense as the paged tier's page and byte evidence: the same
/// snapshot, query, and ceilings produce the same totals and the same terminal status,
/// independent of worker count or scheduling.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct GovernorEvidence {
    /// Consumption charged per dimension.
    pub consumed: ResourceVector,
    /// The ceilings in force, echoed so the evidence is self-describing.
    pub limits: ResourceVector,
    /// The governor that stopped the operation, or `None` on the complete path.
    pub tripped: Option<TrippedGovernor>,
    /// Every invocation a `SILENT` clause absorbed, one record per failed invocation,
    /// in ascending order ([`SilencedInvocation`]'s `Ord`) so the list does not depend on
    /// how the evaluation was scheduled.
    pub silenced: SilencedEvidence,
    /// Every XPath F&O error a numeric operation raised that the query language
    /// absorbed into an unbound value — an expression error is not a query error
    /// (SPARQL 1.1 §17.2) — counted per code, in code order: `1 / 0` is
    /// `err:FOAR0001`, a cast outside the target's value space `err:FORG0001`, a
    /// cast of `NaN` to a decimal `err:FOCA0002`. A code that never occurred is
    /// absent, so the complete path of an error-free query reports an empty list.
    pub expression_errors: ExpressionErrorEvidence,
}

impl purrdf_hash::error::StructuredError for GovernorEvidence {
    fn visit<'error>(&'error self, visitor: &mut dyn purrdf_hash::error::ErrorVisitor<'error>) {
        use purrdf_hash::error::ErrorValue;
        let Self {
            consumed,
            limits,
            tripped,
            silenced,
            expression_errors,
        } = self;
        visitor.variant("governor-evidence");
        visitor.value(Some("consumed"), ErrorValue::Record(consumed));
        visitor.value(Some("limits"), ErrorValue::Record(limits));
        visitor.value(
            Some("tripped"),
            tripped
                .as_ref()
                .map_or(ErrorValue::Absent, |value| ErrorValue::Record(value)),
        );
        visitor.value(Some("silenced"), ErrorValue::Record(silenced));
        visitor.begin_list(Some("expression_errors"), expression_errors.len());
        for (code, count) in expression_errors {
            visitor.begin_record(None, "governor-expression-error");
            visitor.value(Some("code"), ErrorValue::Code(code.qname()));
            visitor.value(Some("count"), ErrorValue::Unsigned(u128::from(*count)));
            visitor.end_record();
        }
        visitor.end_list();
    }
}

impl GovernorEvidence {
    /// Owned capacity of the receipt's variable-sized invocation/error records.
    /// Fixed fields are included by the enclosing receipt's own layout.
    #[must_use]
    pub fn retained_bytes(&self) -> Option<usize> {
        self.silenced.retained_bytes()
    }
    /// Start fresh evidence for an operation running under `limits`.
    ///
    /// Build this per execution. Governor state is operation-local; sharing it across
    /// queries would drain one query's budget into the next.
    #[must_use]
    pub const fn new(limits: ResourceVector) -> Self {
        Self {
            consumed: ResourceVector::ZERO,
            limits,
            tripped: None,
            silenced: SilencedEvidence::empty(),
            expression_errors: crate::SmallVec::new(),
        }
    }

    /// Every invocation a `SILENT` clause absorbed, in the field's ascending order.
    #[must_use]
    pub fn silenced(&self) -> &[SilencedInvocation] {
        &self.silenced
    }

    /// Every numeric expression error the operation absorbed, counted per XPath F&O
    /// code, in code order (see the field's docs).
    #[must_use]
    pub fn expression_errors(&self) -> &[(purrdf_xsd::ErrorCode, u64)] {
        &self.expression_errors
    }

    /// Consumption charged per dimension.
    #[must_use]
    pub const fn consumed(&self) -> ResourceVector {
        self.consumed
    }

    /// The ceilings in force for this operation.
    #[must_use]
    pub const fn limits(&self) -> ResourceVector {
        self.limits
    }

    /// The governor that stopped the operation, or `None` if it completed.
    #[must_use]
    pub const fn tripped(&self) -> Option<TrippedGovernor> {
        self.tripped
    }

    /// Consumption charged on one dimension.
    #[must_use]
    pub const fn consumed_in(&self, dimension: ResourceDimension) -> u64 {
        self.consumed.get(dimension)
    }

    /// The inclusive ceiling in force on one dimension.
    #[must_use]
    pub const fn limit_for(&self, dimension: ResourceDimension) -> u64 {
        self.limits.get(dimension)
    }

    /// Whether the operation completed without any governor tripping.
    #[must_use]
    pub const fn is_complete(&self) -> bool {
        self.tripped.is_none()
    }
}

impl purrdf_hash::error::StructuredError for SilencedEvidenceAllocationError {
    purrdf_hash::error_visit! {
        Reserve(cause) => "silenced-evidence-reserve" { "cause" => Cause(cause) },
        Shared(cause) => "silenced-evidence-shared" { "cause" => Cause(cause) },
    }
}

#[cfg(test)]
mod tests {
    use crate::ir::{PageFault, PageFaultKind, PageId, PagedQueryLimits};

    use super::*;

    const ALL_STOP_CAUSES: [StopCause; 2] = [StopCause::Cancelled, StopCause::Deadline];

    #[test]
    fn resource_vector_unbounded_is_not_bounded_on_any_dimension() {
        let vector = ResourceVector::UNBOUNDED;
        for &dimension in ResourceDimension::ALL {
            assert_eq!(vector.get(dimension), u64::MAX, "{}", dimension.label());
            assert!(!vector.is_bounded(dimension), "{}", dimension.label());
        }
        assert!(!vector.any_bounded());

        let one_bound = vector.with(ResourceDimension::Fuel, 7);
        assert!(one_bound.any_bounded());
        assert!(one_bound.is_bounded(ResourceDimension::Fuel));
        assert!(!one_bound.is_bounded(ResourceDimension::AnswerRows));
        assert_eq!(one_bound[ResourceDimension::Fuel], 7);
    }

    #[test]
    fn resource_vector_zero_is_bounded_on_every_dimension() {
        let vector = ResourceVector::ZERO;
        for &dimension in ResourceDimension::ALL {
            assert_eq!(vector.get(dimension), 0, "{}", dimension.label());
            assert!(vector.is_bounded(dimension), "{}", dimension.label());
        }
        assert!(vector.any_bounded());
    }

    #[test]
    fn saturating_add_does_not_overflow_at_u64_max() {
        let mut vector = ResourceVector::ZERO;
        vector.saturating_add_assign(ResourceDimension::Fuel, u64::MAX);
        vector.saturating_add_assign(ResourceDimension::Fuel, 1);
        assert_eq!(vector.get(ResourceDimension::Fuel), u64::MAX);

        vector.set(ResourceDimension::IntermediateCells, u64::MAX - 1);
        vector.saturating_add_assign(ResourceDimension::IntermediateCells, 9);
        assert_eq!(vector.get(ResourceDimension::IntermediateCells), u64::MAX);

        let mut peak = ResourceVector::ZERO;
        peak.max_assign(ResourceDimension::IntermediateCells, 40);
        peak.max_assign(ResourceDimension::IntermediateCells, 12);
        assert_eq!(peak.get(ResourceDimension::IntermediateCells), 40);
        peak.max_assign(ResourceDimension::IntermediateCells, 41);
        assert_eq!(peak.get(ResourceDimension::IntermediateCells), 41);
    }

    #[test]
    fn every_dimension_label_is_unique_and_stable() {
        let labels: Vec<&'static str> = ResourceDimension::ALL
            .iter()
            .map(|dimension| dimension.label())
            .collect();
        assert_eq!(
            labels,
            vec![
                "fuel",
                "answer-rows",
                "intermediate-cells",
                "scratch-bytes",
                "remote-requests",
                "udf-depth",
                "pages",
                "bytes",
                "live-bytes",
            ]
        );
        let mut sorted = labels.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), ResourceDimension::COUNT);

        let mut indexes: Vec<usize> = ResourceDimension::ALL
            .iter()
            .map(|dimension| dimension.index())
            .collect();
        indexes.sort_unstable();
        assert_eq!(indexes, (0..ResourceDimension::COUNT).collect::<Vec<_>>());
    }

    #[test]
    fn every_tripped_governor_label_is_unique_and_stable() {
        let mut labels: Vec<&'static str> = ResourceDimension::ALL
            .iter()
            .map(|&dimension| {
                TrippedGovernor::Budget {
                    dimension,
                    limit: 0,
                    consumed: 0,
                }
                .label()
            })
            .collect();
        assert_eq!(
            labels,
            vec![
                "fuel-exhausted",
                "answer-cap-exhausted",
                "cardinality-exhausted",
                "scratch-exhausted",
                "remote-exhausted",
                "udf-depth-exhausted",
                // Spelled exactly like the paged tier's own error variants.
                "page-budget-exceeded",
                "byte-budget-exceeded",
                "live-bytes-exhausted",
            ]
        );
        for cause in ALL_STOP_CAUSES {
            labels.push(TrippedGovernor::Stopped { cause }.label());
        }
        assert_eq!(labels[ResourceDimension::COUNT], "cancelled");
        assert_eq!(labels[ResourceDimension::COUNT + 1], "deadline-exceeded");
        for &dimension in ResourceDimension::ALL {
            labels.push(
                TrippedGovernor::Refused {
                    dimension,
                    limit: 0,
                    estimate: 1,
                }
                .label(),
            );
        }
        assert_eq!(
            labels[ResourceDimension::COUNT + 2 + 2],
            "cardinality-admission-refused",
            "the refusal label must name the dimension, and must be distinguishable from \
             the same dimension's exhausted-budget label"
        );

        let mut sorted = labels.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), labels.len(), "labels must be distinct");

        assert_eq!(
            TrippedGovernor::Budget {
                dimension: ResourceDimension::Fuel,
                limit: 10,
                consumed: 10,
            }
            .to_string(),
            "fuel budget exceeded: consumed 10, limit 10"
        );
        assert_eq!(
            TrippedGovernor::Stopped {
                cause: StopCause::Deadline,
            }
            .to_string(),
            "deadline exceeded"
        );
        assert_eq!(
            TrippedGovernor::Refused {
                dimension: ResourceDimension::IntermediateCells,
                limit: 100,
                estimate: 4_096,
            }
            .to_string(),
            "intermediate-cells admission refused: estimated 4096, limit 100",
            "the prose must say ESTIMATED, never consumed: nothing ran"
        );
    }

    #[test]
    fn precedence_is_a_total_order_over_every_governor() {
        let budget = |dimension| TrippedGovernor::Budget {
            dimension,
            limit: 0,
            consumed: 1,
        };
        let refused = |dimension| TrippedGovernor::Refused {
            dimension,
            limit: 0,
            estimate: 1,
        };

        // The documented order, highest priority first. Ranks are positional, so this
        // list IS the contract: reordering it is a breaking change to every consumer that
        // renders a simultaneous trip.
        let documented = [
            TrippedGovernor::Stopped {
                cause: StopCause::Cancelled,
            },
            TrippedGovernor::Stopped {
                cause: StopCause::Deadline,
            },
            refused(ResourceDimension::IntermediateCells),
            refused(ResourceDimension::Fuel),
            refused(ResourceDimension::AnswerRows),
            refused(ResourceDimension::ScratchBytes),
            refused(ResourceDimension::RemoteRequests),
            refused(ResourceDimension::UdfDepth),
            refused(ResourceDimension::Pages),
            refused(ResourceDimension::Bytes),
            refused(ResourceDimension::LiveBytes),
            budget(ResourceDimension::IntermediateCells),
            budget(ResourceDimension::Fuel),
            budget(ResourceDimension::AnswerRows),
            budget(ResourceDimension::ScratchBytes),
            budget(ResourceDimension::RemoteRequests),
            budget(ResourceDimension::UdfDepth),
            budget(ResourceDimension::Pages),
            budget(ResourceDimension::Bytes),
            budget(ResourceDimension::LiveBytes),
        ];
        for (expected, governor) in documented.into_iter().enumerate() {
            assert_eq!(
                u32::from(governor.precedence_rank()),
                u32::try_from(expected).expect("the rank fits"),
                "{} is ranked out of the documented order",
                governor.label()
            );
        }

        // Every governor this vocabulary can express is covered, and no two share a rank —
        // a shared rank would make a simultaneous trip resolve by argument order instead
        // of by contract.
        let mut ranks: Vec<u8> = ResourceDimension::ALL
            .iter()
            .flat_map(|&dimension| {
                [
                    budget(dimension).precedence_rank(),
                    refused(dimension).precedence_rank(),
                ]
            })
            .collect();
        for cause in ALL_STOP_CAUSES {
            ranks.push(TrippedGovernor::Stopped { cause }.precedence_rank());
        }
        assert_eq!(
            ranks.len(),
            documented.len(),
            "the documented order must cover every expressible governor"
        );
        ranks.sort_unstable();
        ranks.dedup();
        assert_eq!(ranks.len(), documented.len(), "ranks must be distinct");

        // Both stop causes outrank every budget and every refusal, on every dimension;
        // and a refusal — decided before the first charge — outranks the ceiling it was
        // decided against.
        for &dimension in ResourceDimension::ALL {
            for cause in ALL_STOP_CAUSES {
                assert!(
                    TrippedGovernor::Stopped { cause }.precedence_rank()
                        < budget(dimension).precedence_rank(),
                    "{} must outrank the {} ceiling",
                    cause.label(),
                    dimension.label()
                );
                assert!(
                    TrippedGovernor::Stopped { cause }.precedence_rank()
                        < refused(dimension).precedence_rank(),
                    "{} must outrank the {} admission refusal",
                    cause.label(),
                    dimension.label()
                );
            }
            assert!(
                refused(dimension).precedence_rank() < budget(dimension).precedence_rank(),
                "the {} admission refusal explains why nothing ran, so it outranks the \
                 same dimension's exhausted budget",
                dimension.label()
            );
        }
    }

    #[test]
    fn paged_limits_round_trip_through_the_resource_vector() {
        for limits in [PagedQueryLimits::UNBOUNDED, PagedQueryLimits::new(3, 4096)] {
            let vector = limits.to_resource_vector();
            assert_eq!(
                PagedQueryLimits::from_resource_vector(vector),
                limits,
                "paged limits must survive the projection unchanged"
            );
        }

        let bounded = PagedQueryLimits::new(3, 4096).to_resource_vector();
        assert_eq!(bounded.get(ResourceDimension::Pages), 3);
        assert_eq!(bounded.get(ResourceDimension::Bytes), 4096);
        assert!(bounded.is_bounded(ResourceDimension::Pages));
        assert!(bounded.is_bounded(ResourceDimension::Bytes));

        let unbounded = PagedQueryLimits::UNBOUNDED.to_resource_vector();
        assert_eq!(unbounded, ResourceVector::UNBOUNDED);
        assert!(!unbounded.any_bounded());
    }

    #[test]
    fn paged_limits_projection_leaves_compute_dimensions_unbounded() {
        let vector = PagedQueryLimits::new(3, 4096).to_resource_vector();
        for dimension in [
            ResourceDimension::Fuel,
            ResourceDimension::AnswerRows,
            ResourceDimension::IntermediateCells,
            ResourceDimension::ScratchBytes,
            ResourceDimension::RemoteRequests,
            ResourceDimension::UdfDepth,
        ] {
            assert_eq!(
                vector.get(dimension),
                u64::MAX,
                "projecting an I/O ceiling must not impose a {} ceiling",
                dimension.label()
            );
            assert!(!vector.is_bounded(dimension), "{}", dimension.label());
        }
    }

    #[test]
    fn stop_cause_round_trips_through_page_fault_kind() {
        for cause in ALL_STOP_CAUSES {
            let kind = PageFaultKind::Stopped(cause);
            let PageFaultKind::Stopped(recovered) = kind else {
                panic!("stopped fault kind must carry a stop cause");
            };
            assert_eq!(recovered, cause);
            assert_eq!(kind.label(), cause.label());
        }
    }

    #[test]
    fn page_fault_constructors_still_build_the_expected_stopped_variant() {
        let page = PageId(3);
        assert_eq!(
            PageFault::cancelled(page, "cancelled by host").kind,
            PageFaultKind::Stopped(StopCause::Cancelled)
        );
        assert_eq!(
            PageFault::deadline_exceeded(page, "host deadline elapsed").kind,
            PageFaultKind::Stopped(StopCause::Deadline)
        );
        assert_eq!(
            PageFault::cancelled(page, "cancelled by host").to_string(),
            "cancelled materializing page 3: cancelled by host"
        );
        assert_eq!(
            PageFault::deadline_exceeded(page, "host deadline elapsed").to_string(),
            "deadline exceeded materializing page 3: host deadline elapsed"
        );
    }

    #[test]
    fn evidence_echoes_its_limits_and_starts_complete() {
        let limits = ResourceVector::UNBOUNDED
            .with(ResourceDimension::Fuel, 100)
            .with(ResourceDimension::AnswerRows, 10);
        let mut evidence = GovernorEvidence::new(limits);
        assert_eq!(evidence.limits(), limits);
        assert_eq!(evidence.consumed(), ResourceVector::ZERO);
        assert_eq!(evidence.tripped(), None);
        assert!(evidence.is_complete());
        assert_eq!(evidence.limit_for(ResourceDimension::Fuel), 100);

        evidence
            .consumed
            .saturating_add_assign(ResourceDimension::Fuel, 101);
        evidence.tripped = Some(TrippedGovernor::Budget {
            dimension: ResourceDimension::Fuel,
            limit: 100,
            consumed: 101,
        });
        assert!(!evidence.is_complete());
        assert_eq!(evidence.consumed_in(ResourceDimension::Fuel), 101);
        assert_eq!(
            evidence.tripped().map(TrippedGovernor::label),
            Some("fuel-exhausted")
        );
    }
}
