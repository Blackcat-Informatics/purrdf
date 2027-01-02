// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Caller-supplied execution governors for the evaluation tier: configuration
//! ([`QueryGovernors`]), the stop-signal primitive ([`StopSignal`] and its two shipped
//! implementations), live operation-local accounting ([`GovernorState`]), and the
//! content-hashed identity of the charge schedule ([`GOVERNOR_PROFILE_ID`],
//! [`GOVERNOR_PROFILE_VERSION`], [`GOVERNOR_PROFILE_DIGEST`]).
//!
//! `lift` holds the partial-lift channel — the third result an operator can produce,
//! carrying the rows it holds together with a machine-checked statement of what they
//! bound — and `soundness` holds the companion static analysis: the one exhaustive algebra visitor
//! that decides what a truncated bag at a node still certifies about the root answer, and
//! — the same computation read for a different purpose — whether the answer cap may be
//! pushed down to that node.
//!
//! Both are **crate-private on purpose**: their types are generic over the dataset's id
//! type and carry interned solution terms, including terms minted into an execution's
//! scratch arena, which cannot outlive the evaluation context that owns them. What crosses
//! the crate boundary instead is the same certificate restated over materialized rows —
//! [`GovernedOutcome`](crate::GovernedOutcome) and
//! [`PartialAnswers`](crate::PartialAnswers), produced by
//! [`NativeSparqlEngine::query_governed`](crate::NativeSparqlEngine::query_governed). Only
//! [`NonMonotoneBarrier`], which names an operator and owns nothing, is public from here.
//!
//! # A governor never changes an answer, only an outcome
//!
//! A resource ceiling decides whether a caller receives the complete answer or a certified
//! interval plus a typed cause. [`PartialAnswers::Certain`](crate::PartialAnswers::Certain)
//! exposes only proven answers; [`PartialAnswers::AtMost`](crate::PartialAnswers::AtMost)
//! exposes only an upper bound; and [`PartialAnswers::Unknown`](crate::PartialAnswers::Unknown)
//! exposes no rows. That is what separates a governor from semantic optionality: it does
//! not alter the query's complete answer, and it never labels an uncertified row as one.
//!
//! # Determinism
//!
//! Charging is deterministic by construction on [`ResourceDimension::Fuel`],
//! [`ResourceDimension::AnswerRows`], and [`ResourceDimension::IntermediateCells`]: the
//! same query over the same data under the same ceilings consumes exactly the same
//! amount and trips at exactly the same point. Parallel evaluation preserves this
//! because charges are accumulated **chunk-locally** ([`ItemCharge`], one record per
//! input row, no atomics and nothing shared) and folded in source-item order
//! ([`GovernorState::commit_ordered_items`]) — the same order-stable reduction
//! `crate::parallel` already uses for errors. A wall-deadline trip is inherently
//! time-dependent and carries no such determinism claim; an injected deadline signal
//! driven by a deterministic poll count does, and the corpus grades that poll schedule.
//!
//! # The schema of a partial result (a stated contract, not an accident)
//!
//! A complete result reports the columns the query produces. A **partial** result reports
//! the columns of the operator arms that were actually evaluated, and for four operators
//! those are not the same thing:
//!
//! | Operator | Truncated arm | Columns reported |
//! |---|---|---|
//! | `JOIN`, `OPTIONAL`, `LATERAL`, `UNION` | left | the **left arm's** columns only |
//! | everything else, and the right arm of all four | — | the node's true columns |
//!
//! When the left arm of one of those four truncates, the right arm is deliberately never
//! evaluated — starting a fresh subtree after the budget is spent is unbounded work a
//! governor must not license — and this engine's column ORDER is chosen during
//! evaluation, not parsed off the query: a basic graph pattern's columns appear in the
//! order the cost-based join order visits them. So the right arm's columns are not
//! derivable without doing the work that was just refused, and reporting a guess would be
//! worse than reporting less.
//!
//! No row is affected: in every one of these cases the surviving rows are exactly the
//! left arm's, or none at all. Only the reported column list is narrower than a complete
//! run's, and a caller that diffs column lists across the complete and partial paths must
//! expect that. Where the true schema *is* derivable without the refused work — every
//! unary operator, `MINUS` (whose schema is its left arm's), `PROJECT` (whose schema is
//! its variable list), and `GROUP BY` (grouping variables then aggregate outputs) — the
//! true schema is reported, including when no rows cross at all.
//!
//! # The vocabulary is a kernel type
//!
//! [`StopCause`], [`ResourceDimension`], [`ResourceVector`], [`TrippedGovernor`], and
//! [`GovernorEvidence`] all live in [`purrdf_core`] so that the demand-paging tier and
//! the evaluation tier name one taxonomy. This module adds only the evaluation tier's
//! configuration, live state, and profile identity.

#[cfg(test)]
mod charge_points;
pub(crate) mod ledger;
pub(crate) mod lift;
pub(crate) mod soundness;

pub use ledger::{
    CertifiedQueryExplanation, NodeCharges, PlanEstimate, ProfileIdentity, QueryExplanation,
};
pub use lift::NonMonotoneBarrier;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::Duration;

use purrdf_core::{
    GovernorEvidence, ResourceDimension, ResourceVector, SilencedInvocation, StopCause,
    TrippedGovernor,
};
use purrdf_hash::sha2::Sha256;

use crate::eval::DEFAULT_UDF_DEPTH;

// ---------------------------------------------------------------------------
// Stop signals
// ---------------------------------------------------------------------------

/// A host-supplied reason to stop evaluating, polled by the evaluator at its charge
/// points.
///
/// A deadline and a cancellation are the same primitive and differ only in the
/// [`StopCause`] reported, so one trait covers both. The evaluator core never reads a
/// clock: every deadline check is a `poll` of one of these.
///
/// # The latching contract (binding on implementors)
///
/// Once `poll` returns `Some(cause)`, it **must** return `Some(cause)` — the same cause —
/// on every later call, forever. An implementation that can un-trip is not a governor: a
/// query that observed its deadline at one charge point and then observed a clear signal
/// at the next would resume past that deadline, and the caller who set the deadline would
/// be told the query completed inside a budget it had already blown through. Latching is
/// what makes "stopped" a terminal state rather than a momentary observation, and it is
/// what lets [`GovernorState`] record the cause once and report it consistently
/// afterwards.
///
/// Both shipped implementations latch: [`CancellationFlag`] by construction (its flag is
/// monotone), [`WallDeadline`] by holding an explicit latch bit that short-circuits every
/// later poll without re-reading the clock.
pub trait StopSignal: Send + Sync + std::fmt::Debug {
    /// The cause, if this signal has fired. Latching: see the trait documentation.
    fn poll(&self) -> Option<StopCause>;

    /// [`Self::poll`], at a checkpoint that stands for `work` units of evaluation since
    /// the previous one.
    ///
    /// The evaluator does not poll at a uniform rate. A scan polls once per candidate,
    /// but a charged row loop under an engaged fuel ceiling polls once every
    /// [`STOP_POLL_FUEL`] units, and a forked row loop once every stride of rows. A
    /// signal that slices evaluation by the amount of work done — rather than only
    /// observing whether it should stop — reads `work` to keep one slice the same size
    /// wherever it falls. The default ignores it.
    ///
    /// Every unit of work reaches exactly one poll. Under an engaged fuel ceiling a unit
    /// is one unit of charged fuel: a charge that does not reach a poll is held in the
    /// governor state's pending work and handed to the next poll, whichever checkpoint
    /// makes it, and fuel a forked row loop's workers already reported is not reported
    /// again when its admissions are committed. A checkpoint with no fuel behind it —
    /// every checkpoint when fuel is not engaged — stands for one unit, its own. So
    /// `work` is at least `1`, and the sum over an execution's polls is its reported
    /// fuel plus the number of polls that had none behind them.
    fn poll_after_work(&self, work: u64) -> Option<StopCause> {
        let _ = work;
        self.poll()
    }
}

/// A shareable cancellation bit a host can flip from any thread.
///
/// Clone it: every clone shares one flag, so a caller keeps a handle, hands another to
/// the engine as an `Arc<dyn StopSignal>`, and cancels a running query through its own
/// handle.
///
/// Latching is by construction — the bit only ever moves from clear to set, and nothing
/// clears it. Build a new flag for a new query rather than resetting one.
#[derive(Debug, Clone)]
pub struct CancellationFlag {
    /// The shared monotone bit. `Relaxed` on both sides is sufficient: it carries no
    /// accompanying data that a reader must see, so there is nothing for an
    /// acquire/release pair to order.
    cancelled: Arc<AtomicBool>,
}

purrdf_hash::default_from_new!(CancellationFlag);

impl CancellationFlag {
    /// A fresh, uncancelled flag; [`Default`] delegates here.
    #[must_use]
    pub fn new() -> Self {
        Self {
            cancelled: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Cancel every clone of this flag. Idempotent, and never reversible.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    /// Whether this flag has been cancelled.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }
}

impl StopSignal for CancellationFlag {
    fn poll(&self) -> Option<StopCause> {
        if self.is_cancelled() {
            Some(StopCause::Cancelled)
        } else {
            None
        }
    }
}

/// The operating system's monotonic clock, in milliseconds since a fixed origin.
///
/// [`std::time::Instant`] is monotonic, so the rewind branch in [`WallDeadline::poll`]
/// is unreachable through this reader. The origin is a process-wide first-read
/// instant; only differences of the returned value are ever meaningful.
#[cfg(not(target_arch = "wasm32"))]
fn monotonic_millis() -> f64 {
    static ORIGIN: OnceLock<std::time::Instant> = OnceLock::new();
    ORIGIN
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_secs_f64()
        * 1000.0
}

/// Where a [`WallDeadline`] reads the time from.
#[derive(Debug)]
enum DeadlineClock {
    /// The installed [`crate::host_source`]'s wall clock, milliseconds since the Unix
    /// epoch. This is a **wall** clock, not a monotonic one — see [`WallDeadline`] for
    /// why that is load-bearing. A source is installed once and never replaced, so the
    /// clock a deadline starts on is the clock every later poll reads.
    Installed(&'static dyn crate::host_source::HostSource),
    /// The operating system's monotonic clock, on a native build with no source
    /// installed.
    #[cfg(not(target_arch = "wasm32"))]
    Monotonic,
    /// A test-scripted millisecond source. A real host clock cannot be made to step
    /// backwards on demand, so the rewind rule is only checkable against a source the
    /// test controls.
    #[cfg(test)]
    Scripted(Arc<ScriptedClock>),
}

impl DeadlineClock {
    /// The clock a new deadline reads: the installed source, or the operating system's
    /// on a native build with none. A build with neither has no clock to offer.
    fn host() -> Result<Self, crate::host_source::HostSourceMissing> {
        if let Some(source) = crate::host_source::installed() {
            return Ok(Self::Installed(source));
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            Ok(Self::Monotonic)
        }
        #[cfg(target_arch = "wasm32")]
        {
            Err(crate::host_source::HostSourceMissing::new(
                crate::host_source::HostInput::Clock,
            ))
        }
    }

    /// Read the current millisecond count.
    fn now_millis(&self) -> f64 {
        match self {
            Self::Installed(source) => source.unix_millis(),
            #[cfg(not(target_arch = "wasm32"))]
            Self::Monotonic => monotonic_millis(),
            #[cfg(test)]
            Self::Scripted(clock) => clock.now_millis(),
        }
    }
}

/// A wall-clock deadline, shipped so that setting one is not a caller obligation.
///
/// Requiring every caller to hand-roll a [`StopSignal`] to get a deadline would be
/// optionality by another name: two callers would arrive at two different notions of
/// "expired". This type is the one clock read on the governor path, and it is not
/// consulted at all when the caller supplies their own signal.
///
/// # Latching
///
/// The first poll that observes expiry sets a latch bit; every later poll short-circuits
/// on that bit without re-reading the clock. `Relaxed` ordering suffices — the bit is
/// monotone and carries no accompanying data. A thread that has not yet observed another
/// thread's latch simply re-reads the clock and reaches the same conclusion, because the
/// expiry predicate below is itself monotone in observed time.
///
/// # The rewind rule
///
/// On wasm32 the clock is `Date.now()`, a wall clock that is NTP-steppable. A
/// backwards step would make a naive `now >= deadline` deadline **un-trippable** — a
/// silent failure in which a query outlives a budget the caller believes is enforced. So
/// the start instant is snapshotted at construction and the deadline latches on **either**
/// `now >= deadline` **or** `now < start`: an observed rewind is treated as expired, never
/// as extra budget. Failing closed is the only safe reading, because the engine cannot
/// distinguish a small clock correction from a large one.
///
/// The rule is written once and enforced on both targets. On native the source is
/// [`std::time::Instant`], which is monotonic, so the rewind branch cannot fire there;
/// it is retained rather than target-gated so that one predicate governs both builds.
#[derive(Debug)]
pub struct WallDeadline {
    /// The clock reading taken at construction, in milliseconds.
    start_millis: f64,
    /// The reading at or after which the deadline has expired, in milliseconds.
    deadline_millis: f64,
    /// The latch. Once set, no later poll reads the clock again.
    expired: AtomicBool,
    /// The time source.
    clock: DeadlineClock,
}

impl WallDeadline {
    /// A deadline `budget` from now.
    ///
    /// A zero budget is valid and expires on the first poll, matching the inclusive,
    /// zero-is-valid reading every other ceiling in this module uses.
    ///
    /// # Panics
    ///
    /// On a build with no operating-system clock (`wasm32-unknown-unknown`) and no
    /// installed [`crate::host_source`]: there is no clock to start the deadline on,
    /// and this signature has no error to return. [`Self::try_after`] returns that
    /// refusal as a value.
    #[must_use]
    pub fn after(budget: Duration) -> Self {
        Self::try_after(budget).unwrap_or_else(|missing| panic!("{missing}"))
    }

    /// A deadline `budget` from now, or the refusal when this build has no clock.
    ///
    /// # Errors
    ///
    /// [`HostSourceMissing`](crate::host_source::HostSourceMissing) on a build with no
    /// operating-system clock and no installed [`crate::host_source`].
    pub fn try_after(budget: Duration) -> Result<Self, crate::host_source::HostSourceMissing> {
        Ok(Self::from_clock(DeadlineClock::host()?, budget))
    }

    /// Whether this deadline has already latched, without consulting the clock.
    #[must_use]
    pub fn has_expired(&self) -> bool {
        self.expired.load(Ordering::Relaxed)
    }

    /// Build a deadline of `budget` against an explicit clock, snapshotting the start.
    fn from_clock(clock: DeadlineClock, budget: Duration) -> Self {
        let start_millis = clock.now_millis();
        Self {
            start_millis,
            deadline_millis: budget.as_secs_f64().mul_add(1000.0, start_millis),
            expired: AtomicBool::new(false),
            clock,
        }
    }

    /// A deadline of `budget` over a test-controlled clock.
    #[cfg(test)]
    fn scripted(clock: &Arc<ScriptedClock>, budget: Duration) -> Self {
        Self::from_clock(DeadlineClock::Scripted(Arc::clone(clock)), budget)
    }
}

impl StopSignal for WallDeadline {
    fn poll(&self) -> Option<StopCause> {
        if self.has_expired() {
            return Some(StopCause::Deadline);
        }
        let now = self.clock.now_millis();
        // Either the budget is spent, or the clock stepped backwards past the start
        // snapshot. A rewind is treated as expiry, never as recovered budget.
        if now >= self.deadline_millis || now < self.start_millis {
            self.expired.store(true, Ordering::Relaxed);
            return Some(StopCause::Deadline);
        }
        None
    }
}

/// A host's cancellation bit and wall deadline, composed into the one [`StopSignal`] a
/// governed call takes.
///
/// `QueryGovernors::with_stop_signal` takes one signal, and every host surface (the C
/// ABI, the WebAssembly binding) offers its caller both sources, so the composition is
/// written here once rather than per host. A simultaneous fire resolves the way the
/// kernel ranks the causes: a cancellation (an explicit decision) ahead of a deadline (an
/// elapsed measurement).
///
/// # Latching
///
/// The first resolved cause is written once into a `OnceLock`, and every later poll
/// returns it without consulting a source again, which is the [`StopSignal`] contract.
#[derive(Debug)]
pub struct HostStopWatch {
    /// The resolved cause, written once.
    latched: OnceLock<StopCause>,
    /// The caller's cancellation bit, when one was supplied.
    cancellation: Option<CancellationFlag>,
    /// The caller's wall deadline, when one was supplied.
    deadline: Option<WallDeadline>,
}

impl HostStopWatch {
    /// A watch over the caller's `cancellation` bit and `deadline`, either of which may be
    /// absent.
    #[must_use]
    pub const fn new(
        cancellation: Option<CancellationFlag>,
        deadline: Option<WallDeadline>,
    ) -> Self {
        Self {
            latched: OnceLock::new(),
            cancellation,
            deadline,
        }
    }

    /// The watch as a shareable signal, or `None` when the caller supplied neither
    /// source: an unarmed watch can never fire, so a governed call is handed no signal
    /// to poll.
    #[must_use]
    pub fn into_signal(self) -> Option<Arc<dyn StopSignal>> {
        (self.cancellation.is_some() || self.deadline.is_some())
            .then(|| Arc::new(self) as Arc<dyn StopSignal>)
    }

    /// Poll every source once, the cancellation ahead of the deadline.
    fn observe(&self) -> Option<StopCause> {
        if self
            .cancellation
            .as_ref()
            .is_some_and(CancellationFlag::is_cancelled)
        {
            return Some(StopCause::Cancelled);
        }
        self.deadline.as_ref().and_then(StopSignal::poll)
    }
}

impl StopSignal for HostStopWatch {
    fn poll(&self) -> Option<StopCause> {
        if let Some(&cause) = self.latched.get() {
            return Some(cause);
        }
        let cause = self.observe()?;
        Some(*self.latched.get_or_init(|| cause))
    }
}

/// A millisecond source a test can step forwards and backwards at will.
#[cfg(test)]
#[derive(Debug)]
struct ScriptedClock {
    /// The reading every [`DeadlineClock::now_millis`] call returns until it is moved.
    millis: Mutex<f64>,
}

#[cfg(test)]
impl ScriptedClock {
    /// A clock reading `millis`.
    fn new(millis: f64) -> Arc<Self> {
        Arc::new(Self {
            millis: Mutex::new(millis),
        })
    }

    /// Move the clock to `millis`, forwards or backwards.
    fn set(&self, millis: f64) {
        *self.millis.lock().expect("scripted clock is uncontended") = millis;
    }

    /// The current reading.
    fn now_millis(&self) -> f64 {
        *self.millis.lock().expect("scripted clock is uncontended")
    }
}

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

/// The dimensions a caller may set a ceiling on.
///
/// Demand-paging ceilings are configured through
/// [`PagedQueryLimits`](purrdf_core::ir::PagedQueryLimits) instead.
pub(crate) const CALLER_SETTABLE_DIMENSIONS: [ResourceDimension; 6] = [
    ResourceDimension::Fuel,
    ResourceDimension::AnswerRows,
    ResourceDimension::IntermediateCells,
    ResourceDimension::ScratchBytes,
    ResourceDimension::RemoteRequests,
    ResourceDimension::UdfDepth,
];

/// The ceiling [`QueryGovernors::METERED`] uses for ordinary metered dimensions:
/// engaged, so the counter runs, and one below the largest representable, so nothing an
/// execution can actually consume reaches it.
const METERING_CEILING: u64 = u64::MAX - 1;

/// Meter every ordinary dimension and retain the default logical UDF depth.
/// The depth default is a configurable policy, not a physical stack guarantee.
const fn metering_limits() -> ResourceVector {
    let mut limits = ResourceVector::UNBOUNDED;
    let mut index = 0;
    while index < CALLER_SETTABLE_DIMENSIONS.len() {
        limits.set(CALLER_SETTABLE_DIMENSIONS[index], METERING_CEILING);
        index += 1;
    }
    limits.set(ResourceDimension::UdfDepth, DEFAULT_UDF_DEPTH);
    limits
}

/// Depth has a deliberate default limit, not the generic metering sentinel.
/// Preserve an explicit `u64::MAX - 1` depth ceiling; `u64::MAX` removes it.
const fn effective_udf_depth_limit(limits: &ResourceVector) -> Option<u64> {
    if limits.is_bounded(ResourceDimension::UdfDepth) {
        Some(limits.get(ResourceDimension::UdfDepth))
    } else {
        None
    }
}

/// The ceiling a caller actually configured for `dimension` in `limits`: `None` for an
/// unbounded dimension and for an ordinary dimension bounded only by
/// [`METERING_CEILING`]. UDF depth always reports its effective logical policy.
/// The one reading behind [`QueryGovernors::caller_ceiling`]
/// and [`GovernorState::caller_ceiling`], so a configuration and the execution built
/// from it cannot disagree about what the caller set.
const fn caller_ceiling_in(limits: &ResourceVector, dimension: ResourceDimension) -> Option<u64> {
    caller_ceiling_for(dimension, limits.get(dimension))
}

const fn caller_ceiling_for(dimension: ResourceDimension, ceiling: u64) -> Option<u64> {
    if ceiling == u64::MAX
        || (ceiling == METERING_CEILING
            && !matches!(
                dimension,
                ResourceDimension::UdfDepth | ResourceDimension::LiveBytes
            ))
    {
        None
    } else {
        Some(ceiling)
    }
}

/// The one reading behind [`QueryGovernors::is_engaged`] and
/// [`GovernorState::is_engaged`].
fn caller_engaged(limits: &ResourceVector, has_stop: bool) -> bool {
    has_stop
        || limits.is_bounded(ResourceDimension::LiveBytes)
        || CALLER_SETTABLE_DIMENSIONS
            .iter()
            .any(|&dimension| limits.is_bounded(dimension))
}

/// Whether `dimension` is compared against the **maximum** of any single observation
/// rather than against a running sum.
///
/// Two dimensions are maxima rather than totals, for the same reason in two different
/// shapes:
///
/// - [`ResourceDimension::IntermediateCells`] bounds how large one operator instance's
///   materialized bag may get. Summing it across operators would make a long, cheap
///   query indistinguishable from a single catastrophic cross product, which is the
///   failure the ceiling exists to stop.
/// - [`ResourceDimension::UdfDepth`] is a nesting *depth*. A query that calls a
///   user-defined function a thousand times at depth one has reached depth one, not
///   depth one thousand; summing it would report a stack that was never that deep and
///   refuse a call chain that never came close to the recursion guard.
///
/// Every other dimension is a genuine cumulative cost and sums.
const fn is_peak_tracked(dimension: ResourceDimension) -> bool {
    matches!(
        dimension,
        ResourceDimension::IntermediateCells | ResourceDimension::UdfDepth
    )
}

/// The fuel interval at which a [`StopSignal`] is polled.
///
/// Polling on every unit of fuel would put a virtual call on the hottest path in the
/// evaluator; polling too rarely lets a deadline overshoot. This value is a build
/// constant, never a knob: a caller-tunable poll interval would make the exact charge
/// point at which a deadline is observed part of the caller's configuration, and two
/// callers would then disagree about where an identical query stopped.
///
/// **It must not be arithmetically related to any fuel ceiling.** If the interval divided
/// (or were divided by) a natural ceiling, the stop poll and the fuel trip would land on
/// the same charge point systematically rather than incidentally, and the precedence rule
/// between them would be exercised by every query instead of by the queries that genuinely
/// race. 4093 is prime, is not a power of two, and is not a round decimal, so it shares no
/// factor with the round decimals and powers of two callers actually pick.
pub const STOP_POLL_FUEL: u64 = 4093;

/// Caller-supplied execution ceilings and stop signal for one query execution.
///
/// Ceilings are **inclusive**: consumption equal to the ceiling is admitted, and only
/// consumption that would exceed it trips. Zero is a valid ceiling and trips on the first
/// charged unit of work — the same reading
/// [`PagedQueryLimits`](purrdf_core::ir::PagedQueryLimits) documents for the I/O tier.
///
/// # There is deliberately no `Default`
///
/// [`Self::UNBOUNDED`] must be named at every construction site. An ambient default would
/// let a code path acquire ungoverned status implicitly — a caller adds a call, forgets
/// the governors, and the compiler says nothing. Governance is a security-relevant policy;
/// acquiring it (or declining it) is always written down.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct QueryGovernors {
    /// The inclusive ceilings in force, one slot per [`ResourceDimension`].
    limits: ResourceVector,
    /// The host-supplied stop signal, if any.
    stop: Option<Arc<dyn StopSignal>>,
}

impl QueryGovernors {
    /// Remove every caller-settable ceiling, including logical UDF depth,
    /// and attach no stop signal. Physical host stack guards remain independent.
    pub const UNBOUNDED: Self = Self {
        limits: ResourceVector::UNBOUNDED,
        stop: None,
    };

    /// Meter ordinary dimensions while retaining the default logical UDF depth.
    ///
    /// Fuel, answer rows, intermediate cells, scratch bytes and remote requests
    /// use the metering ceiling. UDF depth deliberately starts at
    /// `DEFAULT_UDF_DEPTH` and can be raised or removed by the caller.
    pub const METERED: Self = Self {
        limits: metering_limits(),
        stop: None,
    };

    /// Bound abstract execution steps.
    #[must_use]
    pub fn with_fuel(mut self, fuel: u64) -> Self {
        self.limits.set(ResourceDimension::Fuel, fuel);
        self
    }

    /// Bound what the query commits to its final answer sequence.
    ///
    /// This is an operational cap, never `LIMIT`: `LIMIT` is query semantics and applies
    /// before the cap is tested.
    ///
    /// # What it counts, per query form
    ///
    /// The cap always denominates the form's own **answer sequence**, because that is the
    /// thing the caller receives:
    ///
    /// | Form | One unit is |
    /// |---|---|
    /// | `SELECT` | one solution row |
    /// | `CONSTRUCT`, `DESCRIBE` | one output statement — an ordinary triple, an RDF 1.2 reifier binding, or an annotation |
    /// | `ASK` | nothing; a boolean has no sequence to bound |
    ///
    /// A graph form is *not* counted in solution rows. One `CONSTRUCT` row can instantiate
    /// a whole template and one `DESCRIBE` row can pull in an entire concise bounded
    /// description, so a caller who capped such a query at a thousand and received a
    /// hundred thousand statements would have no governor at all.
    ///
    /// The boundary is inclusive on every form: an answer whose size equals the cap is
    /// complete, and one unit more is a trip.
    #[must_use]
    pub fn with_max_answers(mut self, rows: u64) -> Self {
        self.limits.set(ResourceDimension::AnswerRows, rows);
        self
    }

    /// Bound the largest intermediate bag, in cells (`rows * columns`).
    ///
    /// Compared against the maximum of any single observation, not a running sum.
    #[must_use]
    pub fn with_max_intermediate_cells(mut self, cells: u64) -> Self {
        self.limits.set(ResourceDimension::IntermediateCells, cells);
        self
    }

    /// Bound bytes minted into the per-query scratch arena by value-constructing
    /// operations, which grow independently of any row or cell count.
    #[must_use]
    pub fn with_max_scratch_bytes(mut self, bytes: u64) -> Self {
        self.limits.set(ResourceDimension::ScratchBytes, bytes);
        self
    }

    /// Bound live native evaluator workspace for a per-call prepared SELECT.
    ///
    /// The inclusive ceiling excludes caller-owned input and the host's own
    /// allocations. Storage admitted for a typed settlement after a trip still
    /// uses the host reservation. An unbounded setting leaves this meter off.
    #[must_use]
    pub fn with_max_live_bytes(mut self, bytes: u64) -> Self {
        self.limits.set(ResourceDimension::LiveBytes, bytes);
        self
    }

    /// Bound host fetches: each `SERVICE` request and each fetch of a `LOAD`, the first
    /// fetch and each redirect hop, counts one. A redirect the host follows itself is part
    /// of its fetch.
    #[must_use]
    pub fn with_max_remote_requests(mut self, requests: u64) -> Self {
        self.limits.set(ResourceDimension::RemoteRequests, requests);
        self
    }

    /// Set the inclusive logical UDF depth ceiling. Zero refuses the first call.
    /// `u64::MAX` removes this ceiling, following [`ResourceVector`]'s convention.
    /// Physical host stack guards are independent of this logical policy.
    #[must_use]
    pub fn with_max_udf_depth(mut self, limit: u64) -> Self {
        self.limits.set(ResourceDimension::UdfDepth, limit);
        self
    }

    /// Remove the logical UDF depth ceiling while retaining every other governor.
    #[must_use]
    pub fn without_udf_depth_limit(self) -> Self {
        self.with_max_udf_depth(u64::MAX)
    }

    /// The effective logical depth policy, independent of metering engagement.
    #[must_use]
    pub const fn max_udf_depth(&self) -> Option<u64> {
        effective_udf_depth_limit(&self.limits)
    }

    /// Attach a host-supplied stop signal (a deadline, a cancellation, or both composed
    /// by the host).
    ///
    /// The signal must latch — see [`StopSignal`].
    #[must_use]
    pub fn with_stop_signal(mut self, signal: Arc<dyn StopSignal>) -> Self {
        self.stop = Some(signal);
        self
    }

    /// The inclusive ceilings in force.
    #[must_use]
    pub const fn limits(&self) -> ResourceVector {
        self.limits
    }

    /// The host-supplied stop signal, if one was attached.
    #[must_use]
    pub fn stop_signal(&self) -> Option<&Arc<dyn StopSignal>> {
        self.stop.as_ref()
    }

    /// Whether any caller-settable governor is engaged.
    ///
    /// `false` means the execution is ungoverned in the sense that matters for cost: no
    /// caller ceiling and no stop signal, so no charge site has anything to enforce.
    /// Logical UDF depth is caller-settable and participates in this decision.
    #[must_use]
    pub fn is_engaged(&self) -> bool {
        caller_engaged(&self.limits, self.stop.is_some())
    }

    /// Whether `dimension` carries a ceiling that must actually be enforced.
    ///
    /// Per-dimension engagement is what keeps a deadline-only configuration from dragging
    /// fuel-charge overhead onto the query: the fuel charge site asks this question about
    /// [`ResourceDimension::Fuel`] alone and short-circuits before touching a counter.
    ///
    /// Logical UDF depth is disengaged under [`Self::UNBOUNDED`].
    #[must_use]
    pub const fn is_engaged_in(&self, dimension: ResourceDimension) -> bool {
        self.limits.is_bounded(dimension)
    }

    /// The ceiling a caller actually configured for `dimension`, as opposed to the
    /// bookkeeping ceiling [`Self::METERED`] installs on every caller-settable dimension
    /// purely to keep its counter running. UDF depth reports its effective logical
    /// policy, including the default retained by [`Self::METERED`].
    ///
    /// A seam that leaves the evaluator and hands a ceiling to something outside it — a
    /// `SERVICE` resolver sizing a remote `LIMIT`, for instance — must never see
    /// `METERING_CEILING`: that value is not a bound anyone asked for, and reporting it
    /// as one would size real infrastructure off a number chosen only so nothing could
    /// reach it. Use this instead of [`Self::is_engaged_in`] combined with
    /// [`Self::limits`] at any such seam. `None` covers both "unbounded" and "bounded
    /// only by the metering sentinel"; `Some(ceiling)` is a ceiling a caller actually
    /// narrowed below that.
    #[must_use]
    pub const fn caller_ceiling(&self, dimension: ResourceDimension) -> Option<u64> {
        caller_ceiling_in(&self.limits, dimension)
    }
}

// ---------------------------------------------------------------------------
// Precedence
// ---------------------------------------------------------------------------

/// Pick the governor that wins when several are true at the same charge point.
///
/// The order itself is the kernel vocabulary's pinned contract,
/// [`TrippedGovernor::precedence_rank`] — stop signal (cancellation ahead of deadline)
/// ahead of the intermediate-cell ceiling, ahead of fuel, the answer cap, scratch bytes,
/// remote requests, and the recursion guard. It is defined once, beside the type, so that
/// every tier resolves a simultaneous trip identically and a new governor cannot be added
/// without being ranked.
///
/// A genuine [`EvalError`](crate::EvalError) outranks all of them: reporting "budget
/// exhausted" for a query that was in fact malformed would hand the caller a partial
/// answer for a question that has no answer. That comparison is made where evaluation
/// results are combined, not here, because this function's domain is [`TrippedGovernor`]
/// alone.
///
/// Because the stop signal is polled every [`STOP_POLL_FUEL`] units, fuel can cross its
/// ceiling *between* polls, and two conditions can become true at different charge points.
/// The rule is therefore: at each charge point, evaluate in precedence order over the
/// conditions **already true at that point** — never over conditions that might become
/// true later. Ties in rank resolve to the first candidate supplied.
#[must_use]
pub fn resolve_precedence<I>(candidates: I) -> Option<TrippedGovernor>
where
    I: IntoIterator<Item = TrippedGovernor>,
{
    candidates
        .into_iter()
        .min_by_key(|governor| governor.precedence_rank())
}

// ---------------------------------------------------------------------------
// Chunk-local accumulation
// ---------------------------------------------------------------------------

/// One **input item's** contribution to an ordered charge fold: the fuel that item spent
/// and the output rows it committed.
///
/// # Why the fold unit is an item and not a chunk
///
/// A chunk-granular ledger is the obvious design and it is wrong. Chunk geometry is
/// derived from `purrdf_par::current_num_threads()` — `crate::parallel` splits `len` items
/// into `len / (threads * 4)`-sized slices — so folding a row loop at chunk granularity
/// would make the reported trip point depend on the machine's thread count, which is
/// exactly the dependence the ordered fold exists to remove. It is also invisible without
/// a test that varies the worker count, because every run on one machine agrees with
/// itself. Recording a charge per *item* and folding those in source-item order gives a
/// trip point that is a pure function of `(query, data, budget)`, while the accumulation
/// stays chunk-local and atomic-free.
///
/// # Why it is two counters and not a full resource vector
///
/// A record with one `u64` per dimension would allocate more per row than the rows
/// themselves cost — an allocation ceiling whose own meter is the largest allocation in
/// the query is not a ceiling. Every dimension a chunked row loop can charge is a count
/// of events, and the two counts below are all of them; the wider dimensions (the
/// intermediate-cell peak, remote requests, scratch bytes) are observed once per operator
/// instance on the main thread, where width costs nothing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ItemCharge {
    /// Fuel this item spent.
    pub fuel: u64,
    /// Output rows this item appended to its operator's output, used to cut the output
    /// at the item the fold refuses. Never charged here — an operator's committed rows
    /// are charged at its own boundary, so counting them again would double-charge.
    pub committed: u64,
}

// ---------------------------------------------------------------------------
// Live state
// ---------------------------------------------------------------------------

const LEGACY_COUNTER_DIMENSIONS: usize = ResourceDimension::LiveBytes.index();

/// Execution ceilings omit the two limits owned by the separate paging tier.
/// Reporting restores those unbounded slots in the shared resource vector.
#[derive(Debug)]
struct ExecutionLimits {
    ordinary: [u64; CALLER_SETTABLE_DIMENSIONS.len()],
    live: u64,
}

impl ExecutionLimits {
    fn from_governors(governors: &QueryGovernors) -> Self {
        let limits = governors.limits();
        Self {
            ordinary: CALLER_SETTABLE_DIMENSIONS.map(|dimension| limits.get(dimension)),
            live: limits.get(ResourceDimension::LiveBytes),
        }
    }

    const fn get(&self, dimension: ResourceDimension) -> u64 {
        if matches!(dimension, ResourceDimension::LiveBytes) {
            self.live
        } else if dimension.index() < self.ordinary.len() {
            self.ordinary[dimension.index()]
        } else {
            u64::MAX
        }
    }

    const fn is_bounded(&self, dimension: ResourceDimension) -> bool {
        self.get(dimension) != u64::MAX
    }

    const fn report(&self) -> ResourceVector {
        let mut limits = ResourceVector::UNBOUNDED;
        let mut index = 0;
        while index < CALLER_SETTABLE_DIMENSIONS.len() {
            limits.set(CALLER_SETTABLE_DIMENSIONS[index], self.ordinary[index]);
            index += 1;
        }
        limits.set(ResourceDimension::LiveBytes, self.live);
        limits
    }

    fn engaged(&self) -> bool {
        self.live != u64::MAX || self.ordinary.iter().any(|limit| *limit != u64::MAX)
    }
}

/// Live, operation-local governor accounting.
///
/// # Build one per execution
///
/// Construct a new state for every execution. Never hold one on an engine and never reuse
/// one across queries: consumption is cumulative, so a shared state would drain one
/// query's budget into the next and produce an intermittent, essentially undiscoverable
/// "this query was fine yesterday" bug. This is the same rule the demand-paging tier
/// states for [`PagedQueryView`](purrdf_core::ir::PagedQueryView) — construct a new view
/// for every operation, because caches, evidence, and limits are operation-local.
///
/// # Every field is `Sync`
///
/// The state is reached through an `Arc` from the evaluation context, which carries a
/// compile-time `Send + Sync` proof, so the counters are atomics, the tripped cell is a
/// write-once [`OnceLock`] rather than a mutex on the hot path, and the abandon flag is a
/// plain [`AtomicBool`].
#[derive(Debug)]
pub struct GovernorState {
    /// The inclusive ceilings in force.
    limits: ExecutionLimits,
    /// Summed consumption, one slot per scalar dimension.
    consumed: [AtomicU64; LEGACY_COUNTER_DIMENSIONS],
    /// Maximum single observations, one slot per dimension. Only peak-tracked dimensions
    /// (see [`is_peak_tracked`]) are reported from here.
    peaks: [AtomicU64; LEGACY_COUNTER_DIMENSIONS],
    /// The governor that stopped this execution. Write-once: the first trip is the
    /// reported trip.
    tripped: OnceLock<TrippedGovernor>,
    /// Best-effort early-abandon hint. See [`GovernorState::should_abandon`].
    abandon: AtomicBool,
    /// The host-supplied stop signal, if any.
    stop: Option<Arc<dyn StopSignal>>,
    /// Work done since the stop signal was last polled, not yet reported to it.
    ///
    /// A fuel charge adds its units here unless it crosses a poll interval, in which
    /// case it polls and reports them itself; every poll drains this counter into the
    /// work it reports ([`StopSignal::poll_after_work`]). So a unit of work is reported
    /// once whichever checkpoint happens to be next — a charge's interval poll, a
    /// scan's per-candidate poll, or a forked row loop's stride poll. Untouched when no
    /// signal is attached.
    pending_work: AtomicU64,
    /// Every invocation a `SILENT` clause absorbed, in the order they were recorded.
    /// Sorted when [`Self::evidence`] reads it, so the report does not depend on how a
    /// forked evaluation was scheduled.
    silenced: Mutex<purrdf_core::SilencedEvidenceBuilder>,
    /// How many numeric expression errors of each XPath F&O code the evaluation
    /// absorbed into unbound values, by [`purrdf_xsd::ErrorCode::ALL`] position.
    expression_errors: [AtomicU64; purrdf_xsd::ErrorCode::ALL.len()],
    workspace: crate::WorkspaceCapability,
}

impl GovernorState {
    /// Fresh state for one execution under `governors`.
    #[must_use]
    pub fn new(governors: &QueryGovernors) -> Self {
        Self::with_workspace(governors, crate::WorkspaceCapability::default())
    }

    pub(crate) fn workspace_capability(&self) -> &crate::WorkspaceCapability {
        &self.workspace
    }

    pub(crate) fn with_workspace(
        governors: &QueryGovernors,
        workspace: crate::WorkspaceCapability,
    ) -> Self {
        Self {
            limits: ExecutionLimits::from_governors(governors),
            consumed: std::array::from_fn(|_| AtomicU64::new(0)),
            peaks: std::array::from_fn(|_| AtomicU64::new(0)),
            tripped: OnceLock::new(),
            abandon: AtomicBool::new(false),
            stop: governors.stop.clone(),
            pending_work: AtomicU64::new(0),
            silenced: Mutex::new(purrdf_core::SilencedEvidenceBuilder::new()),
            expression_errors: std::array::from_fn(|_| AtomicU64::new(0)),
            workspace,
        }
    }

    /// Count one numeric expression error of `code` the evaluation absorbed into an
    /// unbound value.
    pub(crate) fn record_expression_error(&self, code: purrdf_xsd::ErrorCode) {
        if let Some(slot) = purrdf_xsd::ErrorCode::ALL
            .iter()
            .position(|candidate| *candidate == code)
        {
            self.expression_errors[slot].fetch_add(1, Ordering::Relaxed);
        }
    }

    /// A shared operation state's records may outlive this query. Each admitted
    /// immutable record retains the producing query's original account.
    pub(crate) fn record_silenced_admitted(
        &self,
        invocation: SilencedInvocation,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<(), crate::EvalError> {
        let workspace = if workspace.is_bounded() {
            workspace
        } else {
            &self.workspace
        };
        let mut current = self
            .silenced
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let bytes = current
            .insertion_bytes::<crate::WorkspaceAllocation>(&invocation)
            .ok_or(crate::EvalError::WorkspaceBoundOverflow)?;
        let admission = workspace
            .charge(u64::try_from(bytes).map_err(|_| crate::EvalError::WorkspaceBoundOverflow)?)?;
        let insertion = if workspace.is_bounded() {
            current.insert_admitted(invocation, admission)
        } else {
            current.insert_resident(invocation)
        };
        insertion.map_err(|_| crate::EvalError::AllocationFailed {
            construct: "SILENT evidence records",
        })
    }

    /// The inclusive ceilings in force.
    #[must_use]
    pub const fn limits(&self) -> ResourceVector {
        self.limits.report()
    }

    /// Charge `amount` against `dimension`, the sequential charge path.
    ///
    /// Arithmetic saturates rather than overflowing. The ceiling is **inclusive**:
    /// consumption equal to the ceiling is admitted, and only consumption that exceeds it
    /// trips. An unbounded dimension can never trip, so the accumulation still runs and
    /// still lands in [`GovernorState::evidence`] — a completed query's cost is how a
    /// caller sizes the next query's budget. Whether the charge site is entered at all is
    /// the caller's short-circuit, through
    /// [`QueryGovernors::is_engaged_in`](QueryGovernors::is_engaged_in).
    ///
    /// Once any governor has tripped the state is sticky: every later charge returns the
    /// same [`TrippedGovernor`] without doing more work.
    ///
    /// A stop signal is polled every [`STOP_POLL_FUEL`] units of
    /// [`ResourceDimension::Fuel`], and additionally at the moment a ceiling is crossed,
    /// so that conditions true at the same charge point resolve through
    /// [`resolve_precedence`] rather than by whichever happened to be tested first.
    ///
    /// The fuel charged is work the stop signal is told about exactly once: see
    /// [`StopSignal::poll_after_work`].
    pub fn charge(&self, dimension: ResourceDimension, amount: u64) -> Result<(), TrippedGovernor> {
        self.charge_work(dimension, amount, false)
    }

    /// [`Self::charge`], where `reported` marks the commit of an admission a forked row
    /// loop's worker already made: the worker polled the stop signal for its work, at a
    /// stride of its rows, while it did it, and it admitted the row only after observing
    /// that no trip had latched. So such a charge counts and crosses a ceiling exactly as
    /// [`Self::charge`] does, but neither polls the signal nor reports the work to it a
    /// second time, and a trip latched since the row was admitted — the stop a later row
    /// of the same loop observed — does not refuse it: on the sequential path that row's
    /// charge was made before the stop was.
    fn charge_work(
        &self,
        dimension: ResourceDimension,
        amount: u64,
        reported: bool,
    ) -> Result<(), TrippedGovernor> {
        self.charge_work_observed(dimension, amount, reported, |_| {})
    }

    /// Observe the exact increment at its atomic charge, including a crossing charge.
    /// A sticky refusal performs no increment and therefore calls no observer.
    fn charge_work_observed(
        &self,
        dimension: ResourceDimension,
        amount: u64,
        reported: bool,
        record: impl FnOnce(u64),
    ) -> Result<(), TrippedGovernor> {
        if !reported && let Some(&tripped) = self.tripped.get() {
            return Err(tripped);
        }

        let Some(slot) = self.consumed.get(dimension.index()) else {
            return self.refuse_counter_live(amount);
        };
        // `try_update`, the non-deprecated name for this atomic, postdates the
        // workspace MSRV floor, so the original name is kept and its deprecation
        // suppressed at this one call site.
        #[allow(deprecated)]
        let previous = slot
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                Some(current.saturating_add(amount))
            })
            .unwrap_or(0);
        let updated = previous.saturating_add(amount);
        record(updated - previous);

        let limit = self.limits.get(dimension);
        if updated > limit {
            return Err(self.trip(TrippedGovernor::Budget {
                dimension,
                limit,
                consumed: updated,
            }));
        }

        if dimension == ResourceDimension::Fuel && self.stop.is_some() && !reported {
            if previous / STOP_POLL_FUEL == updated / STOP_POLL_FUEL {
                self.note_work(amount);
            } else {
                self.check_stop_after(amount)?;
            }
        }

        Ok(())
    }

    /// Hold `units` of work for the next poll of the stop signal to report.
    ///
    /// For a checkpoint that does work between polls without charging fuel for it — a
    /// forked row loop's worker, whose rows are admitted after the join. A no-op when
    /// no signal is attached, so an execution without one pays nothing.
    pub(crate) fn note_work(&self, units: u64) {
        if units > 0 && self.stop.is_some() {
            self.pending_work.fetch_add(units, Ordering::Relaxed);
        }
    }

    /// Poll `signal` at a checkpoint that stands for `work` units of evaluation not yet
    /// noted, draining the pending work into the same report.
    fn poll_signal(&self, signal: &dyn StopSignal, work: u64) -> Option<StopCause> {
        let pending = self.pending_work.swap(0, Ordering::Relaxed);
        signal.poll_after_work(pending.saturating_add(work).max(1))
    }

    /// Admit a transient working set of `amount` bytes against `dimension`'s
    /// ceiling without adding it to the running sum: refused exactly when the bytes
    /// already charged plus `amount` would exceed the ceiling.
    ///
    /// For memory an operation holds only while it runs — the digits of an
    /// arbitrary-precision product, the text of a canonical rendering before it is
    /// minted — so that the peak an execution can reach (everything it has minted,
    /// plus the one transient in flight) stays under the ceiling, while a long query
    /// of many such operations is not charged as though it held all of them at once.
    /// Whatever the operation leaves behind is minted into the scratch arena and
    /// charged there.
    pub(crate) fn admit_transient(
        &self,
        dimension: ResourceDimension,
        amount: u64,
    ) -> Result<(), TrippedGovernor> {
        if let Some(&tripped) = self.tripped.get() {
            return Err(tripped);
        }
        let Some(slot) = self.consumed.get(dimension.index()) else {
            return self.refuse_counter_live(amount);
        };
        let consumed = slot.load(Ordering::Relaxed);
        let would = consumed.saturating_add(amount);
        let limit = self.limits.get(dimension);
        if would > limit {
            return Err(self.trip(TrippedGovernor::Budget {
                dimension,
                limit,
                consumed: would,
            }));
        }
        Ok(())
    }

    /// Record `observed` as a single observation of a peak-tracked `dimension`.
    ///
    /// The ceiling is compared inclusively against the **maximum** of any single
    /// observation, never against a running sum: this dimension bounds how large one
    /// intermediate bag may get, not how many bags a query is allowed to build.
    pub fn observe_peak(
        &self,
        dimension: ResourceDimension,
        observed: u64,
    ) -> Result<(), TrippedGovernor> {
        if let Some(&tripped) = self.tripped.get() {
            return Err(tripped);
        }

        let Some(slot) = self.peaks.get(dimension.index()) else {
            return self.refuse_counter_live(observed);
        };
        slot.fetch_max(observed, Ordering::Relaxed);

        let limit = self.limits.get(dimension);
        if observed > limit {
            return Err(self.trip(TrippedGovernor::Budget {
                dimension,
                limit,
                consumed: observed,
            }));
        }
        Ok(())
    }

    /// Poll the stop signal, latching a fired signal into the tripped cell.
    ///
    /// Returns the cause the signal reported, which — because signals latch — is stable
    /// for the rest of the execution. If some other governor tripped first, that earlier
    /// trip stays the reported one: precedence is evaluated over conditions true at a
    /// charge point, and an earlier point's conditions were resolved when they were true.
    ///
    /// The poll reports the work pending since the previous one, or one unit — this
    /// checkpoint's own — when none is (see [`StopSignal::poll_after_work`]).
    pub fn poll_stop(&self) -> Option<StopCause> {
        self.poll_stop_after(0)
    }

    /// [`Self::poll_stop`] at a checkpoint that stands for `work` units of evaluation
    /// that no charge has reported, on top of the pending work every poll drains (see
    /// [`StopSignal::poll_after_work`]).
    pub fn poll_stop_after(&self, work: u64) -> Option<StopCause> {
        let cause = self.poll_signal(self.stop.as_deref()?, work)?;
        self.tripped
            .get_or_init(|| TrippedGovernor::Stopped { cause });
        self.abandon.store(true, Ordering::Relaxed);
        self.settle_live_workspace();
        Some(cause)
    }

    /// The host-supplied stop signal this execution runs under, if one was attached.
    ///
    /// Handed to seams that leave the evaluator and can block there — the `SERVICE`
    /// federation source is the one that exists today. A signal that only the evaluator
    /// can poll is unpollable for exactly as long as the evaluator is not running, which
    /// is precisely the window a federated call occupies, so the signal has to travel
    /// with the call rather than wait for it to return.
    #[must_use]
    pub fn stop_signal(&self) -> Option<&Arc<dyn StopSignal>> {
        self.stop.as_ref()
    }

    /// Record a trip observed **outside** the evaluator, by a seam that was handed this
    /// execution's stop signal (see [`Self::stop_signal`]).
    ///
    /// Resolved against any stop condition already true and write-once, exactly as an
    /// evaluator-side trip is: the first trip stays the reported one. Without this, a
    /// federated call that stopped would report a truncation the evidence knew nothing
    /// about — a result the caller is told is partial beside a receipt that says every
    /// governor is intact.
    pub fn record_trip(&self, candidate: TrippedGovernor) -> TrippedGovernor {
        self.trip(candidate)
    }

    // The workspace observes simultaneous live allocations. Scalar counter
    // APIs have no ownership or refund information with which to admit them.
    fn refuse_counter_live(&self, estimate: u64) -> Result<(), TrippedGovernor> {
        let dimension = ResourceDimension::LiveBytes;
        if !self.is_engaged_in(dimension) {
            return Ok(());
        }
        Err(self.trip(TrippedGovernor::Refused {
            dimension,
            limit: self.limits.get(dimension),
            estimate,
        }))
    }

    /// Resolve an account denial only after the workspace releases its lock.
    pub(crate) fn record_live_denial(&self) -> Option<TrippedGovernor> {
        if !self.is_engaged_in(ResourceDimension::LiveBytes) {
            return None;
        }
        self.workspace
            .live_denial()
            .map(|candidate| self.record_trip(candidate))
    }

    fn settle_live_workspace(&self) {
        if self.limits.is_bounded(ResourceDimension::LiveBytes) {
            self.workspace.settle();
        }
    }

    /// The governor that stopped this execution, or `None` if none has.
    #[must_use]
    pub fn tripped(&self) -> Option<TrippedGovernor> {
        self.tripped.get().copied()
    }

    /// Consumption reported for `dimension`: the maximum single observation for a
    /// peak-tracked dimension, and the running sum otherwise.
    #[must_use]
    pub fn consumed_in(&self, dimension: ResourceDimension) -> u64 {
        if dimension == ResourceDimension::LiveBytes {
            return if self.is_engaged_in(dimension) {
                self.workspace.live_peak()
            } else {
                0
            };
        }
        let slot = dimension.index();
        if is_peak_tracked(dimension) {
            self.peaks[slot].load(Ordering::Relaxed)
        } else {
            self.consumed[slot].load(Ordering::Relaxed)
        }
    }

    /// A snapshot of this execution's consumption, ceilings, and trip.
    ///
    /// Produced on the complete path as well as the exhausted one: "completed, cost N
    /// fuel, peak M cells" is how a caller sizes a budget in the first place.
    #[must_use]
    pub fn evidence(&self) -> GovernorEvidence {
        let mut evidence = GovernorEvidence::new(self.limits());
        for &dimension in ResourceDimension::ALL {
            evidence
                .consumed
                .set(dimension, self.consumed_in(dimension));
        }
        evidence.tripped = self.tripped();
        evidence.silenced = self
            .silenced
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .snapshot();
        evidence.expression_errors = purrdf_xsd::ErrorCode::ALL
            .iter()
            .zip(&self.expression_errors)
            .filter_map(|(code, count)| {
                let count = count.load(Ordering::Relaxed);
                (count > 0).then_some((*code, count))
            })
            .collect();
        evidence
    }

    /// A best-effort hint that a governor has already tripped and in-flight work can stop.
    ///
    /// Read with [`Ordering::Relaxed`], so a worker may observe it late — or never — and
    /// that is deliberate.
    ///
    /// **This flag bounds *actual* work only. It is NEVER consulted to decide the reported
    /// trip point.** The reported trip is a pure function of the query, the data, and the
    /// budget, computed by the ordered fold in [`Self::commit_ordered_items`]. Letting a
    /// `Relaxed` read influence *where* a query stopped would make the answer depend on
    /// worker count and scheduling — the same query, data, and budget would produce
    /// different partial answers on different machines, which is precisely the property
    /// the ordered fold exists to guarantee.
    ///
    /// # Where the ordered fold does not reach
    ///
    /// The fold covers the chunked row loops that carry an [`ItemCharge`] ledger, and the
    /// forked `FILTER` and `BIND` row loops, whose workers record each row's admission in
    /// a ledger of their own (`crate::row_checkpoint::RowCheckpoint`) that is committed
    /// through `Self::commit_reported_items` after the join. What the fork-per-worker
    /// lane (`parallel::par_chunk_try_map_init`) must not do is charge from inside a
    /// worker, because a worker shares this state through an `Arc` and would charge it
    /// directly, in no order. That is bought by refusing the fork rather than by ordering
    /// it: the lane is only entered when the row expression **cannot charge**, which is
    /// decided once, in `EvalCtx::may_fork_row_loop`. Ordinary expression evaluation
    /// charges nothing, so the only expression excluded is one that re-enters
    /// evaluation. So the reported consumption is exact on both lanes, and neither buys
    /// it by giving up parallelism on a query shape that did not need it.
    #[must_use]
    pub fn should_abandon(&self) -> bool {
        self.abandon.load(Ordering::Relaxed)
    }

    /// Whether `dimension` carries a ceiling this execution must enforce.
    ///
    /// This is the predicate every charge site tests **before** touching a counter, and
    /// it is what makes an ungoverned dimension free: one `Copy` array read and one
    /// compare, no atomic, no allocation. Per-dimension rather than per-execution so
    /// that a caller who set only a deadline never pays fuel-charge overhead.
    #[inline]
    #[must_use]
    pub const fn is_engaged_in(&self, dimension: ResourceDimension) -> bool {
        self.limits.is_bounded(dimension)
    }

    /// The ceiling a caller actually configured for `dimension`. The per-execution twin
    /// of [`QueryGovernors::caller_ceiling`] — reads this state's captured limits rather
    /// than the configuration it was built from, which is what a seam reached through
    /// `EvalCtx::governor_state` (a `SERVICE` resolver, for instance) has
    /// access to. See that method for why `Some` is withheld from the metering sentinel.
    #[must_use]
    pub const fn caller_ceiling(&self, dimension: ResourceDimension) -> Option<u64> {
        caller_ceiling_for(dimension, self.limits.get(dimension))
    }

    /// The captured logical depth policy, including when metering is disengaged.
    #[must_use]
    pub const fn max_udf_depth(&self) -> Option<u64> {
        self.caller_ceiling(ResourceDimension::UdfDepth)
    }

    /// Whether **any** caller-settable governor is engaged in this execution.
    ///
    /// The per-execution twin of [`Self::is_engaged_in`], and the same question
    /// [`QueryGovernors::is_engaged`] answers about the configuration this state was
    /// built from. Logical UDF depth participates like every caller-settable dimension.
    ///
    /// The evaluator asks this to decide whether a per-row expression loop may be forked
    /// across workers at all — see `EvalCtx::may_fork_row_loop`.
    #[must_use]
    pub fn is_engaged(&self) -> bool {
        self.stop.is_some() || self.limits.engaged()
    }

    /// Charge `amount` against `dimension`, **only if** that dimension carries a ceiling.
    ///
    /// The short-circuit is the whole point: see [`Self::is_engaged_in`].
    ///
    /// # Errors
    ///
    /// The governor that stopped this execution, once one has.
    #[inline]
    pub fn charge_if_engaged(
        &self,
        dimension: ResourceDimension,
        amount: u64,
    ) -> Result<(), TrippedGovernor> {
        if self.is_engaged_in(dimension) {
            self.charge(dimension, amount)
        } else {
            Ok(())
        }
    }

    /// Charge a final-output dimension even after another governor has already latched.
    ///
    /// Ordinarily a latched trip stops every later charge immediately. The answer cap is
    /// the one exception: it constrains the payload crossing the public boundary, so a
    /// prior fuel/deadline/cell trip must not license more rows or graph statements than
    /// the caller allowed. This method advances the requested counter and reports the
    /// already-latched governor on overflow, preserving first-trip precedence. With no
    /// prior trip it is exactly [`Self::charge`].
    pub(crate) fn charge_final_output(
        &self,
        dimension: ResourceDimension,
        amount: u64,
    ) -> Result<(), TrippedGovernor> {
        let Some(latched) = self.tripped() else {
            return self.charge(dimension, amount);
        };

        let Some(slot) = self.consumed.get(dimension.index()) else {
            return self.refuse_counter_live(amount);
        };
        // `try_update`, the non-deprecated name for this atomic, postdates the
        // workspace MSRV floor, so the original name is kept and its deprecation
        // suppressed at this one call site.
        #[allow(deprecated)]
        let previous = slot
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                Some(current.saturating_add(amount))
            })
            .unwrap_or(0);
        let updated = previous.saturating_add(amount);
        if updated > self.limits.get(dimension) {
            Err(latched)
        } else {
            Ok(())
        }
    }

    /// Charge one occurrence of `point` against fuel, only if fuel carries a ceiling.
    ///
    /// # Errors
    ///
    /// The governor that stopped this execution, once one has.
    #[inline]
    pub fn charge_point_if_engaged(&self, point: ChargePoint) -> Result<(), TrippedGovernor> {
        self.charge_if_engaged(ResourceDimension::Fuel, point.cost())
    }

    /// Charge engaged fuel and attribute exactly what this charge added, without a
    /// racy counter snapshot. `reported` retains ordered worker replay's stop semantics.
    pub(crate) fn charge_fuel_observed(
        &self,
        amount: u64,
        reported: bool,
        record: impl FnOnce(u64),
    ) -> Result<(), TrippedGovernor> {
        if self.is_engaged_in(ResourceDimension::Fuel) {
            self.charge_work_observed(ResourceDimension::Fuel, amount, reported, record)
        } else {
            Ok(())
        }
    }

    /// Record `observed` as a single observation of `dimension`, only if that dimension
    /// carries a ceiling.
    ///
    /// # Errors
    ///
    /// The governor that stopped this execution, once one has.
    #[inline]
    pub fn observe_peak_if_engaged(
        &self,
        dimension: ResourceDimension,
        observed: u64,
    ) -> Result<(), TrippedGovernor> {
        if self.is_engaged_in(dimension) {
            self.observe_peak(dimension, observed)
        } else {
            Ok(())
        }
    }

    /// Fold per-**item** charges in source-item order, returning the first item index at
    /// which a ceiling is crossed, the number of output rows committed strictly before
    /// that item, and the governor that tripped.
    ///
    /// This is the one ordered fold: see [`ItemCharge`] for why a row loop must be folded
    /// per item rather than per chunk — a chunk-granular sibling is deliberately not
    /// offered, because its granularity is the wrong one and an API that lets a caller
    /// reach for it invites a bug no single-machine test can see — and
    /// [`Self::should_abandon`] for why the best-effort abandon flag is never read here.
    ///
    /// Each item is charged through [`Self::charge`], the same sequential charge path a
    /// non-parallel operator uses, so a forced-sequential run and a forced-parallel run
    /// of the same operator over the same rows trip at the same item by construction
    /// rather than by two implementations agreeing.
    ///
    /// Items after the crossing are not folded in: their work is not part of the
    /// certified prefix, so charging for it would report a cost the answer does not
    /// reflect. Actual work may still overshoot the reported trip point by at most one
    /// parallel round, because every chunk already in flight runs to completion before
    /// this fold discovers the crossing. Reported work is exact.
    pub fn commit_ordered_items(
        &self,
        per_item: &[ItemCharge],
    ) -> Option<(usize, u64, TrippedGovernor)> {
        self.fold_ordered_items(per_item, false, |_| {})
    }

    /// The ordered fold with exact attribution of each atomic fuel increment.
    pub(crate) fn commit_ordered_items_observed(
        &self,
        per_item: &[ItemCharge],
        record: impl FnMut(u64),
    ) -> Option<(usize, u64, TrippedGovernor)> {
        self.fold_ordered_items(per_item, false, record)
    }

    /// [`Self::commit_ordered_items`] for items whose work the stop signal was already
    /// polled for by the workers that did it — a forked row loop polls at a stride of its
    /// rows while it runs, and its admissions are committed here after the join. The fold
    /// charges and trips exactly as [`Self::commit_ordered_items`] does, so the trip lands
    /// at the item the sequential charge path trips at. It declines to poll and report the
    /// same work a second time, and a trip latched after the items were admitted does not
    /// refuse them (see `charge_work`).
    pub(crate) fn commit_reported_items(
        &self,
        per_item: &[ItemCharge],
    ) -> Option<(usize, u64, TrippedGovernor)> {
        self.fold_ordered_items(per_item, true, |_| {})
    }

    /// The one ordered fold behind [`Self::commit_ordered_items`] and
    /// [`Self::commit_reported_items`].
    fn fold_ordered_items(
        &self,
        per_item: &[ItemCharge],
        reported: bool,
        mut record: impl FnMut(u64),
    ) -> Option<(usize, u64, TrippedGovernor)> {
        let mut committed = 0_u64;
        for (index, item) in per_item.iter().enumerate() {
            if let Err(tripped) =
                self.charge_work_observed(ResourceDimension::Fuel, item.fuel, reported, &mut record)
            {
                return Some((index, committed, tripped));
            }
            committed = committed.saturating_add(item.committed);
        }
        None
    }

    /// The ceiling on `dimension` (`u64::MAX` when it is not engaged). A forked row loop
    /// reads it with [`Self::consumed_in`] for the headroom its workers admit their
    /// arbitrary-precision work against.
    pub(crate) fn limit_for(&self, dimension: ResourceDimension) -> u64 {
        self.limits.get(dimension)
    }

    /// How many successive charges of `cost` fuel the ceiling still admits, or `None`
    /// when fuel is not engaged.
    ///
    /// A pure read: nothing is charged. The ceiling is inclusive, so the answer is the
    /// whole number of `cost`s that fit between the consumption so far and the ceiling —
    /// the index of the charge [`Self::charge`] would refuse, were nothing else charged
    /// in between. A forked row loop reads it to fork only the rows it can admit; the
    /// ordered commit after the join remains what decides.
    pub(crate) fn fuel_admits(&self, cost: u64) -> Option<u64> {
        if !self.is_engaged_in(ResourceDimension::Fuel) {
            return None;
        }
        if self.tripped().is_some() {
            return Some(0);
        }
        let consumed = self.consumed[ResourceDimension::Fuel.index()].load(Ordering::Relaxed);
        let headroom = self
            .limits
            .get(ResourceDimension::Fuel)
            .saturating_sub(consumed);
        Some(headroom / cost.max(1))
    }

    /// Latch a trip, resolving it against any stop signal that is already firing.
    ///
    /// The signal is polled here — once per execution, at the single moment a ceiling is
    /// crossed — so that a stop condition already true at this charge point outranks the
    /// ceiling, per [`resolve_precedence`]. The tripped cell is write-once, so an earlier
    /// trip stays the reported one.
    fn trip(&self, candidate: TrippedGovernor) -> TrippedGovernor {
        let stopped = self
            .stop
            .as_deref()
            .and_then(|signal| self.poll_signal(signal, 0))
            .map(|cause| TrippedGovernor::Stopped { cause });
        let winner = resolve_precedence(stopped.into_iter().chain(std::iter::once(candidate)))
            .unwrap_or(candidate);
        let latched = *self.tripped.get_or_init(|| winner);
        self.abandon.store(true, Ordering::Relaxed);
        self.settle_live_workspace();
        latched
    }

    /// Poll the stop signal and convert a fired signal into a trip.
    fn check_stop_after(&self, work: u64) -> Result<(), TrippedGovernor> {
        match self.poll_stop_after(work) {
            Some(cause) => Err(self.trip(TrippedGovernor::Stopped { cause })),
            None => Ok(()),
        }
    }
}

// ---------------------------------------------------------------------------
// Profile identity
// ---------------------------------------------------------------------------

/// The identifier of the execution-governor profile this build implements.
///
/// A fuel budget is meaningless across builds unless the schedule that spends it is
/// pinned. A consumer pins this identifier, [`GOVERNOR_PROFILE_VERSION`],
/// [`GOVERNOR_PROFILE_DIGEST`], and [`GOVERNOR_CORPUS_DIGEST`] together: the first two say
/// which schedule was agreed, the third says exactly what that schedule is, and the fourth
/// says which evidence was agreed to demonstrate it.
///
/// This is an IDENTIFIER, not a vocabulary term: a bare token rather than an IRI,
/// precisely so nothing can dereference it, assert with it, or mistake it for an ontology
/// PurRDF does not publish.
///
/// `docs/SPARQL-GOVERNOR-PROFILE.md` is the consumer-facing specification of everything
/// these four constants name.
pub const GOVERNOR_PROFILE_ID: &str = "purrdf-sparql-governors";

/// The version of [`GOVERNOR_PROFILE_ID`] this build implements.
///
/// Incremented by any change to what a given query costs, to the precedence order, or to
/// the inclusive-boundary rule — i.e. by any change that could move the point at which a
/// caller's budget trips. A change that cannot move a charge (a refactor, a clearer
/// diagnostic) does not increment it, which is what makes the number worth pinning.
///
/// # v2
///
/// [`CHARGE_SCHEDULE`] is byte-identical to v1 — every point and every cost — so a v1
/// budget still means the same *events*. What changed is how many of those events a
/// governed query performs, on one query shape: an expression-embedded `EXISTS` used to
/// be re-evaluated once per pool chunk, because each chunk forked a child whose `EXISTS`
/// memo was a snapshot, and the chunk count is derived from the machine's thread count.
/// A governed row loop no longer forks when its expression can re-enter evaluation (see
/// `EvalCtx::may_fork_row_loop`), so the inner
/// pattern is evaluated once. On a 1500-row `FILTER EXISTS` that is 148 597 fuel before
/// and 9 004 after — and, more to the point, 13 507 on one worker versus 57 036 on eight
/// before, versus one number on any machine after. A budget sized against v1 for such a
/// query was sized against the machine that measured it, which is precisely what a pinned
/// profile exists to prevent, so the number moves rather than the guarantee.
///
/// # v3
///
/// [`CHARGE_SCHEDULE`] is again byte-identical — no point moved and no cost changed — and
/// again the *number of events* a query performs did. The answer cap and `LIMIT` are now
/// pushed down the certified prefix-monotone spine — the same certificate
/// [`NonMonotoneBarrier`] is the negative half of — so a leaf under a row ceiling stops
/// scanning at the ceiling instead of materialising its whole output and having it cut at
/// the root.
/// `SELECT * WHERE { ?s ?p ?o } LIMIT 10` over a million quads used to charge a million
/// `bgp-candidate-quad` points and then discard all but ten rows; it now charges eleven.
/// Every answer is unchanged — the pushdown is licensed by the same certificate that
/// governs partial answers, and the pushed ceiling is one row above the cap precisely so
/// the cap can still tell "exactly full" from "overflowed" — but a budget sized against v2
/// for a `LIMIT`ed query was sized against work this build no longer does, so the number
/// moves.
///
/// v3 also adds [`TrippedGovernor::Refused`], which can stop an execution before its first
/// charge, and applies the answer cap to `CONSTRUCT` and `DESCRIBE` output statements.
/// Neither changes a charge; both change which executions reach one.
///
/// # v4
///
/// The first version in which [`CHARGE_SCHEDULE`] is **not** byte-identical to v1: it gains
/// [`ChargePoint::UpdateMutatedQuad`], because SPARQL `UPDATE` became governable
/// (`NativeSparqlEngine::update_governed`) and a mutation is work a budget has to be able
/// to bound. `CLEAR ALL`, `MOVE`, `COPY`, `ADD`, `LOAD` and the `DATA` forms do work
/// proportional to the *store*, not to the request text, and none of it passes through an
/// algebra node — so without this point a caller could set every ceiling on this crate and
/// still have `CLEAR ALL` run to completion over a hundred million quads, reporting zero
/// consumption. A ceiling that a whole operation kind cannot reach is not a ceiling.
///
/// No *query* charges it: a query mutates nothing, so a budget sized against v3 for a query
/// buys exactly the same execution under v4. The number moves anyway, because the schedule
/// moved and the schedule is what the digest describes.
///
/// # v5
///
/// [`CHARGE_SCHEDULE`] gains two points, because the evaluator gained a second producer
/// whose bag size an outside party picks: a **property-function call**
/// ([`crate::property_fn::PropertyFunction`]) invokes host code from predicate position and
/// ingests whatever rows that host relation chooses to emit.
///
/// - [`ChargePoint::PropertyFunctionInvocation`] is charged once per relation invocation —
///   once per driving row, the unit of work a relation actually performs.
/// - [`ChargePoint::PropertyFunctionRow`] is charged once per emitted row admitted into the
///   call's bag, through the same governed ingest core `SERVICE` charges
///   [`ChargePoint::RemoteRowIngested`] through.
///
/// Without them a call's whole cost rode the generic per-node accounting every algebra node
/// pays — one [`ChargePoint::AlgebraNodeEntry`] on the way in and one
/// [`ChargePoint::CommittedOutputRow`] per committed row on the way out — which prices a
/// relation that emits a million rows from one invocation exactly as it prices one that
/// emits ten, and prices a thousand invocations that each emit nothing at nothing at all. A
/// ceiling that cannot see the work a host relation performs is not a ceiling on it.
///
/// No query without a registered property function charges either point, so a budget sized
/// against v4 for such a query buys exactly the same execution under v5. The number moves
/// anyway, because the schedule moved and the schedule is what the digest describes.
///
/// v5 also teaches admission control to price a call: a property-function node contributes
/// [`PropertyFunction::rows_per_invocation`](crate::property_fn::PropertyFunction::rows_per_invocation)
/// to the plan survey (see `crate::bgp::survey_pattern_plans`), so a relation that declares a
/// bound above the caller's cell ceiling is refused before it opens a cursor rather than
/// metered while it fills memory.
///
/// # v6
///
/// [`CHARGE_SCHEDULE`] gains two more points, because an aggregate — `COUNT`, `SUM`,
/// `GROUP_CONCAT`, every other built-in in `crate::modifier`'s fold, and every registered
/// [`crate::agg_fn::CustomAggregate`] alike — is a **third** producer whose per-group work an
/// outside party (the data, not the plan) sizes, and until v6 that work was as invisible to
/// the schedule as a property-function relation's was before v5: a `GROUP_CONCAT` folding a
/// million rows into one group priced at roughly one `algebra-node-entry` plus one
/// `committed-output-row`, exactly as a `GROUP_CONCAT` folding ten did.
///
/// - [`ChargePoint::AggregateInvocation`] is charged once per `(group, aggregate expression)`
///   pair — the fold's init/finish overhead, charged uniformly whether the expression folds
///   through the built-in `crate::modifier` path or dispatches to a registered
///   [`crate::agg_fn::CustomAggregate`], because both instantiate the same init/step/finish
///   shape and a caller's budget should not need to know which one a given aggregate function
///   happens to be.
/// - [`ChargePoint::AggregateAccumulation`] is charged once per value a group folds — once per
///   `step` call the fold path would make, including a value `DISTINCT` later discards: the
///   work of producing that value (evaluating its argument expression, or its custom-aggregate
///   argument tuple) and inspecting it against the running `DISTINCT` set already happened by
///   the time the dedup check runs, so the charge is placed before that check rather than
///   after it.
///
/// Both points are charged from the one dispatch path `crate::modifier::eval_aggregate` and
/// `crate::modifier::eval_custom_aggregate` share, so a built-in and a custom aggregate over
/// the same shape of group cost the same fuel. No query without an aggregate charges either
/// point, so a budget sized against v5 for such a query buys exactly the same execution under
/// v6. The number moves anyway, because the schedule moved and the schedule is what the
/// digest describes.
///
/// # v7
///
/// [`CHARGE_SCHEDULE`] gains three points: deterministic evidence for which of the
/// evaluator's two `EXISTS`/`NOT EXISTS` strategies (`crate::enf`'s module doc states the
/// one-definition theorem the two implement) answered a given site, and how much of the
/// per-row definition path's inner bag a governed evaluation actually consumed.
///
/// - [`ChargePoint::ExistsProbeAnswered`] is charged once per DISTINCT memoized-probe
///   evaluation (an `exists_inner_cache` miss) — not once per outer row a shared index
///   answers, so `k` distinct sites/schemas evaluated under the probe strategy across `N`
///   outer rows charge this point `k` times, never `N`.
/// - [`ChargePoint::ExistsDefinitionAnswered`] is the per-row definition path's twin,
///   charged once per DISTINCT μ-restriction memo evaluation (an `exists_definition_memo`
///   miss) — `k` distinct correlated-variable restrictions across `N` outer rows charge
///   this point `k` times, never `N`. See `crate::expr::exists`'s doc for the memo's
///   `(pattern, graph, schema, restriction)` key and its per-evaluation lifecycle.
/// - [`ChargePoint::ExistsInnerSolutionsConsumed`] is charged once per row the definition
///   path's substituted-and-first-witness-wrapped inner actually materializes, for each
///   `ExistsDefinitionAnswered` evaluation — bounded at 1 by the `Slice{0, Some(1)}` wrap
///   (`crate::enf`'s module doc, "truncated-at-one-witness is complete for emptiness") in
///   every production evaluation; a differential test seam evaluates the unwrapped control
///   to observe the un-truncated count instead.
///
/// No query without a correlated `EXISTS`/`NOT EXISTS` charges any of the three, so a
/// budget sized against v6 for such a query buys exactly the same execution under v7. The
/// number moves anyway, because the schedule moved and the schedule is what the digest
/// describes.
///
/// # v8
///
/// [`CHARGE_SCHEDULE`] gains one point,
/// [`ChargePoint::PropertyFunctionWork`], because v5 priced a host relation by the two
/// quantities the *engine* can see — how many times it was asked, and how many rows it
/// handed back — and for a whole class of relation neither of those is where the work is.
/// A nearest-neighbour search over a million vectors that returns the five closest costs
/// one `property-function-invocation` and five `property-function-row`s: six units for a
/// million distance computations, priced identically to a six-row table scan. A budget is
/// then a number about the answer's size rather than about the execution, which is the
/// thing a governor exists to bound.
///
/// The point is charged from the quantity the relation itself reports through
/// [`PfCursor::take_work`](crate::property_fn::PfCursor::take_work) — the only party that
/// can see inside its own search. Three properties keep that from being a budget-evasion
/// channel or a budget-fabrication one:
///
/// - It is charged, not trusted-and-ignored: the engine multiplies the reported count by
///   this point's cost and spends it, so a relation that over-reports exhausts its
///   caller's budget and a relation that under-reports is still bounded by every other
///   ceiling in force (the invocation point, the row point, the intermediate-cell peak,
///   the wall deadline). Under-reporting can make a query *cheaper* than it should be; it
///   cannot make one *unsound*, and no engine-side measure can see inside host code to do
///   better.
/// - It is read after every pull, including the terminating one, so a cursor that does its
///   work lazily and a cursor that does it all in `open` are charged the same total.
/// - It defaults to zero. Every relation written against v5's seam — including
///   [`MemoryRelation`](crate::property_fn::MemoryRelation) — reports no work and charges
///   nothing, so a budget sized against v7 for such a query buys exactly the same
///   execution under v8. The number moves anyway, because the schedule moved and the
///   schedule is what the digest describes.
///
/// # v9
///
/// [`CHARGE_SCHEDULE`] is byte-identical to v8 — no point moved and no cost changed — and
/// a query that completes makes the same charges it made under v8. What v9 pins is their
/// **order** in every per-row loop, and with it the row a ceiling trips at:
///
/// - **Admission is interleaved with the work it admits.** `FILTER`, `BIND` and `UNFOLD`
///   charge [`ChargePoint::RowExpressionEvaluation`] for input row `i` immediately before
///   row `i`'s own work — its expression, and for `UNFOLD` the ingest of every row its
///   composite expands to — rather than charging every row in one sweep ahead of the
///   loop. So the canonical order is `admission(0), work(0), admission(1), work(1), …`.
///   Where the per-row work charges nothing, the charges themselves are the sweep's and
///   the rows each fuel ceiling admits are unchanged. Where it charges — an expression
///   embedding `EXISTS` or calling a SPARQL- or expression-bodied function, and every
///   `UNFOLD` whose expansion meets the intermediate-cell ceiling — a ceiling now trips
///   at the admission or the work of the row the budget actually ran out on, where v8
///   admitted every row first and tripped inside the first row's work.
/// - **A forked row loop trips at the sequential row.** A forked `FILTER` or `BIND`
///   records each row's admission in its worker and commits the admissions in source
///   order after the join (`GovernorState::commit_reported_items`), so it charges the
///   same sequence, trips at the same row and certifies the same prefix as the same loop
///   evaluated sequentially. Under an engaged fuel ceiling or an attached stop signal,
///   every per-row checkpoint observes an already-latched trip before the row's work, on
///   either path.
/// - **Aggregate accumulation passes the same checkpoint.** A group's
///   [`ChargePoint::AggregateAccumulation`] charges are made through the one per-row
///   checkpoint the three operators above use; their points and order are v8's.
/// - **Work reaches the stop signal once.** The work a poll reports
///   ([`StopSignal::poll_after_work`]) is the fuel charged since the previous poll, held
///   in the state between polls, rather than an estimate per checkpoint that two
///   checkpoints could both claim. A forked loop's workers poll once a stride of their own
///   rows — one row with only a signal attached, one [`STOP_POLL_FUEL`] interval's worth
///   of admissions under fuel — while the work runs, and the commit after the join polls
///   no more; v8 polled while charging the sweep, ahead of the work. This moves no
///   charge; it moves where a signal is polled inside a forked loop under fuel, and so
///   where a signal that fires after a given number of polls is observed there.
///
/// A budget sized against v8 for a query whose per-row work charges nothing buys the same
/// execution under v9. One sized for a `FILTER EXISTS`, a function-calling `BIND` or a
/// cell-bounded `UNFOLD` may now stop at a different row, and the number moves so that a
/// consumer pinning v8 learns it.
///
/// # v10
///
/// The fuel schedule remains byte-identical to v9. Scratch accounting follows
/// ownership: each computed-term arena charges its own growth, independently of
/// separately charged aggregate survivor buffers, accumulator state and child
/// arenas. Those charges cannot mask a later arena allocation. Clearing or
/// replacing an arena starts a new watermark; an independently evaluated copy
/// charges the retention it owns, while repeated checkpoints charge no byte twice.
///
/// Fresh blank allocation retains concrete identity reservations and charges
/// their labels. Source-input registration and each mint checkpoint the scratch
/// ceiling immediately; a stateful user-function child also charges its own copy
/// of the parent's reservations. A trip withholds incomplete expression/template
/// output and aborts staged UPDATE mutations before publication.
///
/// A scratch ceiling sized against v9 can therefore stop earlier under v10,
/// including after an aggregate's final value is interned. Consumers must
/// remeasure such ceilings rather than carry the old number across versions.
///
/// # v11
///
/// [`CHARGE_SCHEDULE`] is byte-identical to v10. Eligible positive operands of
/// ordinary joins now receive the driver's bindings, so indexed candidate visits
/// and committed rows replace work over an independent relation. An OPTIONAL's
/// positive right operand is evaluated once per driver occurrence, which changes
/// its [`ChargePoint::AlgebraNodeEntry`] count and the order of its row charges.
/// Eligible correlated `EXISTS`/`NOT EXISTS` bodies use native row restrictions
/// and the first-witness definition path instead of materializing an independent
/// probe relation, moving their candidate and existence-evidence charges too.
///
/// The complete answers retain their scope and bag multiplicity. Fuel totals and
/// budget-cut points can move, and carried columns change intermediate-cell
/// widths. Admission also prices the selected seeded execution and relation-local
/// join domains. Consumers must remeasure fuel and cell ceilings for these query
/// shapes; a budget sized against v10 does not identify the execution it buys in v11.
///
/// # v12
///
/// [`CHARGE_SCHEDULE`] and every query charge remain byte-identical to v11.
/// Governed UPDATE checks stop before each bulk named-graph declaration withdrawal,
/// including metadata-only entries, and after freezing its private branch before
/// publishing it. These additional checkpoints can move an observable stop cut point;
/// graph declarations are not repriced as quad mutations and row fuel is unchanged.
///
/// # v13
///
/// The schedule is unchanged; what [`ChargePoint::RowExpressionEvaluation`] counts
/// moves, because `xsd:integer` and `xsd:decimal` became exact at every size. An
/// operation whose operands do not both fit machine words runs on the
/// arbitrary-precision tower, where one `*` over two million-digit integers is
/// billions of limb operations and its result millions of digits. Priced by one
/// occurrence like any other expression, such a product was invisible to every fuel
/// ceiling, and a query squaring a value a few times (`BIND(?x * ?x AS ?y)` chained)
/// could run until memory ran out.
///
/// Every operation on the tower — arithmetic, comparison, the unary functions, a
/// cast, the rendering of a result (a value of one-digit coefficient can have a
/// million-digit text), a `SUM`/`AVG`/`MIN`/`MAX`/`ORDER BY` or statistical fold over
/// such values, and decimal division under every policy — now charges
/// `row-expression-evaluation` once per unit of its own cost estimate (the base-`1e9`
/// limb operations [`purrdf_xsd::numeric::numeric_cost`] and its siblings compute
/// from the operand sizes alone) and admits its working bytes against the
/// scratch-byte ceiling, before it runs. The admission is refused when the bytes
/// would not fit beside everything the query has already minted, and is not added to
/// the running total. Other operations on machine-word operands charge nothing
/// extra. Decimal division also uses the tower for machine-word operands, so its
/// cost is admitted under the default policy as well.
///
/// The charges reach the governor in the evaluation's own order on every host. A
/// governed `FILTER`, `BIND`, `GROUP BY` or `OPTIONAL` filter still forks; each worker
/// records every charge its rows, groups or left rows make from inside their evaluation,
/// the arena's growth included, and the loop's ordered commit after the join makes them
/// again in source order on the evaluation's own context, counting the workers' mints
/// into its arena as it goes (`crate::row_checkpoint`). So the trip, the consumption and
/// the answer of a governed query are those of its loops run in order, as the wasm32
/// build runs them, whatever the thread count. A forked loop of v12 dropped the terms its
/// workers minted and did not keep (a query's constants, intermediate values), so it
/// charged less scratch than the same loop run in order; against it the pinned corpus
/// moves in three places: the `concat` cases charge the 465 scratch bytes the in-order
/// loop charges (353 before), `exists-inner-counters` charges 153 (76 before), and a
/// custom aggregate's scratch over-bound certifies the in-order fold's empty prefix. A
/// forked loop runs in small blocks its workers take in input order; the workers share
/// one running total of their spend and every worker stops once it passes the headroom,
/// so what a loop holds past its ceiling is about one block in flight per worker. On
/// 4,400 rows of 1.75 MB of scratch each, under a 400,000,000-byte ceiling, peak memory
/// is 438 MB on 1 thread, 505 MB on 8 and 536 MB on 32, the data taking 67 MB.
///
/// # v14
///
/// The schedule stays unchanged. Arbitrary-precision numeric costs now measure
/// binary `u64` limbs, including eight-byte storage, binary arithmetic and
/// decimal base conversion. Constant-time shape bounds are conservative and
/// cannot take exact-decimal exponent shortcuts. Machine-word dispatch remains
/// unchanged. Consumers must remeasure numeric fuel and scratch ceilings.
///
/// # v15
///
/// The schedule stays unchanged. Evidence-bearing `EXISTS`/`NOT EXISTS` evaluates
/// the original body and retains every alternative witness instead of entering
/// the ordinary definition path's synthetic first-witness `Slice`. Its node-entry
/// and output charges therefore describe the body actually executed; an empty
/// property-function body charges one fewer node entry. Evidence preservation
/// also retains algebra nodes whose normalization could discard declarations.
/// An unused relation registry does not select this execution path. Consumers
/// must remeasure fuel ceilings and stop cut points for evidence-bearing queries.
///
/// # v16
///
/// Appends native-function-work. Native kernels price their own documented
/// internal chunks, share physical admission, and stop between chunks. Existing
/// seventeen point labels and prices retain their order and values.
///
/// # v17
///
/// The schedule stays unchanged. Default exact-branch division now attempts the
/// terminating quotient first and otherwise rounds to eighteen fractional
/// digits, half to even. This changes both the retained value and the work
/// charged through `row-expression-evaluation`, including AVG's final division.
/// A budget sized against v16 can therefore trip at another computation.
///
/// # v18
///
/// The point schedule stays unchanged. Exact-only numeric values and exact temporal
/// seconds now retain and admit arbitrary-precision results through the governed
/// evaluator. Temporal arithmetic, comparison, timezone adjustment and rendering
/// charge their actual numeric work and scratch instead of the former bounded or
/// zero-cost path. Even when a query's answer is unchanged, its fuel and scratch
/// cut points can move; consumers must remeasure those ceilings.
///
/// # v19
///
/// The point schedule stays unchanged. Structural reifier probes narrow bound
/// triple components before emitting BGP candidates, so unrelated reifier rows
/// no longer consume candidate fuel. Annotation predicate/object ranges preserve
/// the same emitted candidates while reducing source rows visited. Statement
/// estimates also participate in join planning. Consumers must remeasure fuel,
/// scratch and intermediate cut points against their actual statement queries.
///
/// # v20
///
/// The point schedule stays unchanged. Snapshot-bound predicate/class counts,
/// positional distinct domains and structural statement statistics guide both
/// dynamic-programming and greedy join ordering. Chronological stores expose
/// conservative physical bounds instead of claiming exact effective counts.
/// Changed orders move candidate, intermediate and scratch charges; consumers
/// must remeasure their query ceilings even when complete answers are unchanged.
///
/// # v21
///
/// The point schedule stays unchanged. A decimal that an operator, function or
/// aggregate computes is rendered with a decimal point and a fractional digit
/// (`4.0`, not `4`), and `SECONDS` returns the seconds field of the lexical form,
/// keeping its leading zero (`05.5`, `00`). Both lengthen the rendered text, so
/// scratch charges and the corpus's pinned costs move even when the numeric value
/// is unchanged; consumers must remeasure their scratch ceilings.
///
/// # v22
///
/// The point schedule stays unchanged. `SECONDS` copies the seconds field of its
/// argument's lexical form (`05.500`, trailing zeros kept) instead of rendering the
/// parsed value, so it no longer charges the decimal rendering work of a wide
/// field and charges the bytes of the field as written. Unary plus returns its
/// operand term as written, so it charges neither the unary operation nor a
/// rendering. The render charge of a computed whole decimal wider than the inline
/// representation prices the emitted text including its `.0`, two bytes more than
/// before. Even when a query's answer is unchanged, its fuel and scratch cut points
/// can move; consumers must remeasure those ceilings.
///
/// # v23
///
/// The point schedule stays unchanged. SPARQL function bodies retain their
/// continuations in admitted heap frames. Logical UDF depth defaults to 32 and
/// can be raised or removed; metering keeps the default, while `UNBOUNDED`
/// removes it. Retained frame storage and the caller's depth policy can move
/// refusal points, so consumers must remeasure their actual query ceilings.
///
/// # v24
///
/// The point schedule stays unchanged. `live-bytes` joins the governed
/// dimensions: a native prepared `SELECT` run under `with_max_live_bytes`
/// admits its evaluator workspace against an inclusive ceiling, allocation-bearing
/// work runs sequentially while the ceiling is engaged, and the evidence reports
/// the granted peak. A query that sets no live-byte ceiling charges and trips
/// exactly as under v23.
///
/// # v25
///
/// The charge schedule stays unchanged. Cartesian joins poll configured host
/// stops before admitting each product row. Governed SELECT cursors can forward
/// committed UNION rows before starting the next arm when the intermediate-cell
/// ceiling is unbounded.
///
/// # v26
/// The charge schedule stays unchanged. Governed SELECT cursors also forward
/// committed UNION rows under a finite intermediate-cell ceiling when their
/// merged width is fixed by the algebra. A later refusal can retain the independently
/// committed prefix of a UNION in a typed incomplete answer.
///
/// # v27
/// The charge schedule stays unchanged. A finite cell ceiling can stop a
/// UNION of graph patterns, paths and joins before later arms start.
///
/// # v28
/// The charge schedule stays unchanged. A property path between two variables whose
/// endpoint a join, `OPTIONAL` or `MINUS` binds is evaluated from the bound nodes, so it
/// charges path frontier expansions for those nodes in place of the whole relation; fuel
/// and its cut points move for such queries even when the answer is unchanged.
///
/// # v29
/// The charge schedule stays unchanged. A property path whose endpoint a join, `OPTIONAL`
/// or `MINUS` binds is walked from the bound nodes, and the walk is charged for its own
/// edges and lookups; under a live-byte ceiling no path is walked back from a bound object.
/// A view whose lookups each read every quad finds the bound starts of a zero-length step
/// in one read, which charges each quad. Fuel and its cut points move for such queries even
/// when the answer is unchanged.
///
/// # v30
/// The charge schedule stays unchanged. Triple patterns joined to a property path with one
/// fixed end can be looked up at the nodes the path reaches, so they charge those lookups
/// in place of every row they match in the graph; fuel, its cut points and the sequence of
/// rows without `ORDER BY` move for such queries.
///
/// # v31
/// The charge schedule stays unchanged. An `ASK` stops at its first solution, and a `SELECT`
/// that ends in a `LIMIT` stops at its last row where the pattern needs no order, grouping or
/// duplicate check. Such a query charges the candidates and rows it reads in place of those of
/// the whole pattern, charges each candidate as it is read under a fuel ceiling, and polls the
/// stop signal at other points. Fuel, cells, scratch and their cut points move for such
/// queries even when the answer is unchanged, and a block of rows can reach a scratch ceiling
/// earlier, so fewer rows can be kept. With a live-byte limit such a `SELECT` reads the whole
/// pattern; an `ASK` with that limit is refused with a configuration error, as before.
/// Where a stop or ceiling makes a property path miss a row, the path ends before the next
/// one if a `LIMIT` or `OFFSET` above it selects by position, and its rows are a positional
/// prefix; elsewhere the rows after the missing one are kept, as answers without a position.
pub const GOVERNOR_PROFILE_VERSION: u32 = 31;

/// The charge schedule, as data rather than as scattered literals.
///
/// Byte-identical from v1 through v3; v4 appends `update-mutated-quad`, v5 appends the two
/// property-function points, v6 appends the two aggregate points, v7 appends the three
/// `EXISTS`-strategy evidence points, and v8 appends `property-function-work`; v9 leaves
/// it unchanged and moves only the order of charges in a per-row loop; v10 also
/// leaves it unchanged and corrects scratch ownership and mint checkpoints; v11
/// leaves it unchanged and moves charged work through binding-driven positive
/// operands and existence restrictions; v12 leaves it unchanged and checks UPDATE
/// declaration work and final publication, and v13 leaves it unchanged and charges
/// arbitrary-precision arithmetic through `row-expression-evaluation` — see
/// [`GOVERNOR_PROFILE_VERSION`] for what each version moved and why.
///
/// Each entry is `(label, cost)`. The labels are a pinned contract — a frozen corpus and
/// a per-node ledger record them — so renaming one is a breaking change, not a cosmetic
/// edit. [`ChargePoint`] is the type-safe index into this table; the table is the single
/// source of both label and cost.
///
/// Every charge point costs one unit in v1. That is deliberate: a schedule whose costs
/// are all 1 makes fuel a count of *observable evaluation events*, which is a quantity a
/// caller can reason about and a corpus can pin, rather than a weighted score whose units
/// mean nothing outside this build. `update-mutated-quad` is priced at one for the same
/// reason: it is one observable event — one quad inserted into, or removed from, the store.
/// So are `property-function-invocation` (one call into a host relation),
/// `property-function-row` (one row that relation emitted and this engine accepted),
/// `aggregate-invocation` (one group folding one aggregate expression),
/// `aggregate-accumulation` (one value folded into a group's running aggregate state),
/// `exists-probe-answered` (one memoized-probe evaluation), `exists-definition-answered`
/// (one per-row-definition evaluation), and `exists-inner-solutions-consumed` (one row the
/// definition path's inner materialized). So is `property-function-work` — one unit of
/// internal work a relation performed and reported, in whatever unit that relation's own
/// documentation names (a distance computation, a posting scanned). The engine cannot
/// define that unit for host code, so it prices it at one and lets the relation say how
/// many; what makes the number comparable across relations is that each one documents its
/// unit, not that the engine imposed one.
pub const CHARGE_SCHEDULE: [(&str, u64); 18] = [
    ("algebra-node-entry", 1),
    ("committed-output-row", 1),
    ("bgp-candidate-quad", 1),
    ("path-frontier-expansion", 1),
    ("row-expression-evaluation", 1),
    ("user-function-invocation", 1),
    ("remote-request-issued", 1),
    ("remote-row-ingested", 1),
    ("update-mutated-quad", 1),
    ("property-function-invocation", 1),
    ("property-function-row", 1),
    ("aggregate-invocation", 1),
    ("aggregate-accumulation", 1),
    ("exists-probe-answered", 1),
    ("exists-definition-answered", 1),
    ("exists-inner-solutions-consumed", 1),
    ("property-function-work", 1),
    ("native-function-work", 1),
];

/// A deterministic counting point in the evaluator, and the type-safe index into
/// [`CHARGE_SCHEDULE`].
///
/// Naming charge points with an enum rather than with strings means a charge site cannot
/// silently spend fuel under a label the schedule does not define, and a schedule entry
/// cannot become unreachable without the compiler noticing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChargePoint {
    /// Entering one algebra node during evaluation.
    AlgebraNodeEntry,
    /// One row committed to an operator's output.
    CommittedOutputRow,
    /// One candidate quad examined while matching a basic graph pattern.
    BgpCandidateQuad,
    /// One property-path frontier node expanded.
    PathFrontierExpansion,
    /// One expression evaluated over one row. Charged per row, not per sub-expression, so
    /// the cost is stable across planner changes.
    RowExpressionEvaluation,
    /// One user-defined function invocation.
    UserFunctionInvocation,
    /// One request issued to a remote endpoint.
    RemoteRequestIssued,
    /// One row ingested from a remote endpoint's response.
    RemoteRowIngested,
    /// One quad inserted into, or removed from, the store by a SPARQL `UPDATE`.
    ///
    /// The only charge point outside the query evaluator, and the only one an algebra node
    /// never raises. It is what makes a mutation's *size* — as opposed to the size of the
    /// `WHERE` clause that computed it — visible to a budget: `CLEAR ALL`, `MOVE`, `COPY`,
    /// `ADD`, `LOAD` and the `DATA` forms all do work proportional to the store rather than
    /// to the request, and none of that work enters the evaluator at all.
    ///
    /// Charged **before** the quads are applied, per operation, so an operation whose
    /// mutation would breach the ceiling makes no mutation rather than a truncated one.
    UpdateMutatedQuad,
    /// One invocation of a host-supplied property-function relation — one `open`, over one
    /// driving row.
    ///
    /// Charged **after** the call's admission refusals and immediately before the relation
    /// is entered, on the same doctrine [`Self::UserFunctionInvocation`] follows: an
    /// invocation the engine refused (an arity mismatch, an access pattern no declared mode
    /// serves) evaluated nothing, and charging for work that never happened would make the
    /// schedule a description of the query text rather than of the execution.
    ///
    /// This is the point that makes the *number of calls* visible to a budget. A relation
    /// that returns nothing still costs a host call per driving row, and a query whose
    /// driving side has a million rows makes a million of them.
    PropertyFunctionInvocation,
    /// One row emitted by a property-function relation and admitted into the call's bag.
    ///
    /// Charged through the shared governed ingest core (`crate::row_ingest`), in emission
    /// order, immediately after the intermediate-cell ceiling is observed and before the
    /// row is interned — the same sequence, in the same order, that
    /// [`Self::RemoteRowIngested`] is charged in. Charging in row order is what makes the
    /// ingested bag a positional prefix of the relation's output, which is what lets a
    /// truncation certificate describe it.
    ///
    /// A row the call *filters* — one disagreeing with a bound argument position, or with
    /// an earlier occurrence of a repeated variable — is never admitted and so never
    /// charged here: it is an ordinary non-match, and it is the relation's own
    /// [`Self::PropertyFunctionInvocation`] charge that already accounts for having asked.
    PropertyFunctionRow,
    /// One `(group, aggregate expression)` pair folded — the fold's init/finish overhead.
    ///
    /// Charged once per call into `crate::modifier::eval_aggregate`, before it dispatches
    /// on which kind of fold the expression names — a built-in's `crate::modifier`-local
    /// fold state or a registered [`crate::agg_fn::CustomAggregate`]'s accumulator — so a
    /// built-in and a custom aggregate over the same group cost the same invocation fuel. A
    /// `SELECT` with `N` aggregate expressions over `G` groups charges this point `N × G`
    /// times regardless of how many rows fall into any group, which is what makes the
    /// **number of groups** — as opposed to the size of the input that produced them —
    /// visible to a budget: a `GROUP BY` fanning out into a million singleton groups used to
    /// cost the same one `algebra-node-entry` and one `committed-output-row` per group that
    /// ten groups would.
    AggregateInvocation,
    /// One value folded into a group's running aggregate state.
    ///
    /// Charged once per value the fold path would pass to `step` — a built-in's argument
    /// expression evaluating to a bound term, or a custom aggregate's positional argument
    /// tuple having every position bound — **before** the `DISTINCT` dedup check, not after
    /// it: producing and inspecting the value against the running `DISTINCT` set is the work
    /// this point prices, and that work already happened by the time a duplicate is
    /// discarded. `COUNT(DISTINCT ?x)` folding a million duplicates of one value therefore
    /// charges this point a million times even though `step` itself runs once — the same
    /// reading [`Self::PropertyFunctionInvocation`] gives a call the engine refused: a value
    /// this point does not see is a value nothing evaluated, never a value that was folded
    /// and then discarded for free.
    ///
    /// A row whose argument expression is honestly unbound — the row never reaches `step`
    /// under any built-in other than `COUNT(*)`, which takes no argument and so charges this
    /// point once per row unconditionally — is not a value this point ever counted: no
    /// expression evaluated to nothing, so no value existed to inspect.
    /// A factorized `COUNT(*)` instead folds one cardinality per component.
    /// It creates no product rows to visit or charge.
    AggregateAccumulation,
    /// One `EXISTS`/`NOT EXISTS` site answered via the memoized evaluate-once probe: an
    /// `exists_inner_cache` miss — the inner pattern (uncorrelated, or correlated but
    /// probe-admissible per `crate::governor::soundness::probe_admissible`) was evaluated
    /// and indexed. A cache
    /// HIT (a later row, or a later site, reusing the same index) charges nothing here — see
    /// [`GOVERNOR_PROFILE_VERSION`]'s v7 note.
    ExistsProbeAnswered,
    /// One `EXISTS`/`NOT EXISTS` site answered via the per-row definition path: an
    /// `exists_definition_memo` miss for the current μ-restriction. A cache hit (a later
    /// outer row sharing the same restricted binding) charges nothing here — see
    /// [`GOVERNOR_PROFILE_VERSION`]'s v7 note.
    ExistsDefinitionAnswered,
    /// One row the definition path's substituted, first-witness-wrapped inner pattern
    /// actually materialized, charged once per row for each [`Self::ExistsDefinitionAnswered`]
    /// evaluation — see [`GOVERNOR_PROFILE_VERSION`]'s v7 note for the production bound of 1.
    ExistsInnerSolutionsConsumed,
    /// One unit of **internal work** a property-function relation performed and reported
    /// through [`PfCursor::take_work`](crate::property_fn::PfCursor::take_work).
    ///
    /// This is the one charge point whose count comes from host code rather than from a
    /// site in this evaluator, and it exists because for a *generator* relation neither of
    /// the two engine-visible quantities is where the cost is: a nearest-neighbour search
    /// that examines a million vectors to return five rows charges one
    /// [`Self::PropertyFunctionInvocation`] and five [`Self::PropertyFunctionRow`]s, which
    /// prices a million distance computations exactly as it prices a six-row table scan.
    ///
    /// The unit is whatever the relation's own documentation says it is — a candidate
    /// examined, a posting decoded — because the engine cannot see inside host code to
    /// define one. What makes the number meaningful is that the relation states its unit;
    /// what keeps it from being a budget-evasion channel is that the reported count is
    /// *spent*, and that every other ceiling stays in force regardless of what a relation
    /// reports. See [`GOVERNOR_PROFILE_VERSION`]'s v8 note.
    ///
    /// The reported count is read after **every** pull, including the terminating one that
    /// returns no row, so a cursor that searches lazily on first `next` and one that
    /// searches eagerly in `open` are charged the same total. A relation that does not
    /// override `take_work` reports zero and charges nothing.
    PropertyFunctionWork,
    /// Documented internal native work, charged before each bounded chunk.
    /// The kernel releases floating control guards before any host stop poll.
    NativeFunctionWork,
}

impl ChargePoint {
    /// Every charge point, in [`CHARGE_SCHEDULE`] order.
    pub const ALL: [Self; CHARGE_SCHEDULE.len()] = [
        Self::AlgebraNodeEntry,
        Self::CommittedOutputRow,
        Self::BgpCandidateQuad,
        Self::PathFrontierExpansion,
        Self::RowExpressionEvaluation,
        Self::UserFunctionInvocation,
        Self::RemoteRequestIssued,
        Self::RemoteRowIngested,
        Self::UpdateMutatedQuad,
        Self::PropertyFunctionInvocation,
        Self::PropertyFunctionRow,
        Self::AggregateInvocation,
        Self::AggregateAccumulation,
        Self::ExistsProbeAnswered,
        Self::ExistsDefinitionAnswered,
        Self::ExistsInnerSolutionsConsumed,
        Self::PropertyFunctionWork,
        Self::NativeFunctionWork,
    ];

    /// This point's row in [`CHARGE_SCHEDULE`], and its column in a
    /// [`NodeCharges`] fuel array.
    ///
    /// Public because the per-node ledger's fuel array is indexed by it: a caller reading
    /// a ledger row needs the same index the schedule uses, and deriving it from a
    /// position in [`Self::ALL`] would be a second, drift-prone copy of this mapping.
    #[must_use]
    pub const fn schedule_index(self) -> usize {
        match self {
            Self::AlgebraNodeEntry => 0,
            Self::CommittedOutputRow => 1,
            Self::BgpCandidateQuad => 2,
            Self::PathFrontierExpansion => 3,
            Self::RowExpressionEvaluation => 4,
            Self::UserFunctionInvocation => 5,
            Self::RemoteRequestIssued => 6,
            Self::RemoteRowIngested => 7,
            Self::UpdateMutatedQuad => 8,
            Self::PropertyFunctionInvocation => 9,
            Self::PropertyFunctionRow => 10,
            Self::AggregateInvocation => 11,
            Self::AggregateAccumulation => 12,
            Self::ExistsProbeAnswered => 13,
            Self::ExistsDefinitionAnswered => 14,
            Self::ExistsInnerSolutionsConsumed => 15,
            Self::PropertyFunctionWork => 16,
            Self::NativeFunctionWork => 17,
        }
    }

    /// This point's pinned schedule label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        CHARGE_SCHEDULE[self.schedule_index()].0
    }

    /// The fuel this point costs under the schedule.
    #[must_use]
    pub const fn cost(self) -> u64 {
        CHARGE_SCHEDULE[self.schedule_index()].1
    }
}

impl std::fmt::Display for ChargePoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

impl GovernorState {
    /// Charge one occurrence of `point` against [`ResourceDimension::Fuel`], at the cost
    /// the schedule defines.
    ///
    /// Charging through the schedule rather than through a literal is what keeps
    /// [`GOVERNOR_PROFILE_DIGEST`] an honest description of what a query actually costs.
    pub fn charge_point(&self, point: ChargePoint) -> Result<(), TrippedGovernor> {
        self.charge(ResourceDimension::Fuel, point.cost())
    }
}

/// The canonical byte encoding of a charge schedule, which
/// [`GOVERNOR_PROFILE_DIGEST`] hashes.
///
/// Line-oriented and unambiguous: the profile identifier, then the profile version, then
/// one `label\tcost` line per entry in table order, every line terminated by `\n`. Tab and
/// newline cannot occur in a label, so no entry can be encoded two ways and no two
/// distinct schedules can encode alike.
fn write_schedule(
    out: &mut impl std::fmt::Write,
    id: &str,
    version: u32,
    schedule: &[(&str, u64)],
) -> std::fmt::Result {
    writeln!(out, "{id}")?;
    writeln!(out, "{version}")?;
    for (label, cost) in schedule {
        writeln!(out, "{label}\t{cost}")?;
    }
    Ok(())
}

/// Hash the one schedule spelling directly from its borrowed fields. No
/// temporary preimage String or decimal conversion String is constructed.
fn schedule_hash(id: &str, version: u32, schedule: &[(&str, u64)]) -> [u8; 32] {
    struct HashText(Sha256);
    impl std::fmt::Write for HashText {
        fn write_str(&mut self, text: &str) -> std::fmt::Result {
            self.0.update(text.as_bytes());
            Ok(())
        }
    }
    let mut text = HashText(Sha256::new());
    write_schedule(&mut text, id, version, schedule).expect("the SHA text sink cannot fail");
    text.0.finalize()
}

/// The lowercase-hex SHA-256 of [`schedule_preimage`].
fn schedule_digest(id: &str, version: u32, schedule: &[(&str, u64)]) -> String {
    let digest = schedule_hash(id, version, schedule);
    purrdf_hash::hex::encode(&digest)
}

/// The content-addressed identity of [`CHARGE_SCHEDULE`]: the lowercase-hex SHA-256 of its
/// canonical encoding (see `schedule_preimage`).
///
/// This is **derived**, not declared. A hand-maintained version number with a "remember to
/// bump it when costs move" convention is a rule enforced by discipline, which is to say
/// not enforced: the one time it is forgotten, a consumer's pinned identity silently
/// describes a schedule that no longer exists and every budget they sized against it is
/// wrong. Hashing the table means a schedule change **cannot** keep the old identity —
/// the digest moves whether or not anyone remembers to move it.
///
/// SHA-256 through the `sha2` crate, which this crate already depends on for the SPARQL
/// digest built-ins and which is pure software with no entropy source, so the derivation
/// is `wasm32-unknown-unknown`-clean and reproducible on every target.
///
/// It is a lazily-initialized `static` rather than a `const` because SHA-256 is not
/// const-evaluable; pinning a literal instead would reintroduce exactly the
/// discipline-enforced identity this value exists to eliminate.
pub static GOVERNOR_PROFILE_DIGEST: LazyLock<String> = LazyLock::new(|| {
    schedule_digest(
        GOVERNOR_PROFILE_ID,
        GOVERNOR_PROFILE_VERSION,
        &CHARGE_SCHEDULE,
    )
});

/// The content-addressed identity of this profile's normative vector corpus.
///
/// The SHA-256 of the corpus freeze manifest, which in turn covers every payload byte of
/// the corpus. Defining it over the manifest rather than over a bespoke traversal means a
/// consumer can reproduce it with one `sha256sum` and without running any of this crate's
/// code — a digest only its author can compute is not one anybody can independently check.
///
/// The corpus is `vectors/sparql-governors/`: for every caller-settable dimension, a zero
/// ceiling, a ceiling equal to the measured cost that must be admitted, and a ceiling one
/// below it that must trip — plus the RDF 1.2 statement layer, the federated `SERVICE`
/// seam, and the certificate each truncation carries. Each case pins its outcome
/// discriminant, its certified rows, and — recorded separately, because a schedule change
/// that cut in the same place would leave the rows identical — what it spent.
///
/// Reproduce it with:
///
/// ```sh
/// sha256sum scripts/conformance-frozen/vectors-sparql-governors.sha256
/// ```
///
/// # What this digest does and does not certify
///
/// It pins the **evidence**, not the behaviour: two builds agreeing on this value agree
/// about which cases and which expected numbers were on the table, which is what makes a
/// disagreement about behaviour legible. Behaviour itself is pinned by
/// [`GOVERNOR_PROFILE_DIGEST`], and the corpus is what demonstrates that this build
/// implements it.
///
/// # Determinism is claimed per dimension, not blanket
///
/// Every case in the corpus that pins rows and a cost does so on the strength of the
/// determinism stated in this module's documentation: [`ResourceDimension::Fuel`], the
/// [`ResourceDimension::AnswerRows`] cap and the [`ResourceDimension::IntermediateCells`]
/// peak charge identically on every run, worker count and hash seed, and the scratch-arena
/// and remote-request counters are functions of the same fixed inputs. The corpus also
/// injects a deadline signal driven only by poll count, pinning zero, boundary and
/// over-bound behavior for the stop-poll schedule independently of any clock.
///
/// A **wall deadline is excluded from that claim and from this corpus's pinned bytes.**
/// Its separate smoke case pins only what is guaranteed — that a trip happened and that
/// it named the deadline. It has no expected rows and no expected cost, because a
/// time-dependent trip point has none to publish. A consumer pinning this digest is
/// pinning evidence about ceilings and polling, not about elapsed time.
pub const GOVERNOR_CORPUS_DIGEST: &str =
    "37f39553602ecd25cd6da06d4b602dd443369f349fc2e58636a810e840df6186";

#[cfg(test)]
mod tests {

    use super::*;

    #[test]
    fn a_host_stop_watch_with_no_source_is_no_signal() {
        assert!(HostStopWatch::new(None, None).into_signal().is_none());
        let armed = HostStopWatch::new(Some(CancellationFlag::new()), None).into_signal();
        let armed = armed.expect("a watch with a cancellation bit is a signal");
        assert_eq!(armed.poll(), None, "an uncancelled bit has not fired");
    }

    #[test]
    fn a_host_stop_watch_ranks_cancellation_ahead_of_deadline_and_latches() {
        let flag = CancellationFlag::new();
        let watch = HostStopWatch::new(
            Some(flag.clone()),
            Some(WallDeadline::after(Duration::ZERO)),
        );
        flag.cancel();
        assert_eq!(watch.poll(), Some(StopCause::Cancelled));
        assert_eq!(
            watch.poll(),
            Some(StopCause::Cancelled),
            "a fired watch stays fired"
        );
    }

    #[test]
    fn a_host_stop_watch_reports_an_expired_deadline_while_uncancelled() {
        let flag = CancellationFlag::new();
        let watch = HostStopWatch::new(
            Some(flag.clone()),
            Some(WallDeadline::after(Duration::ZERO)),
        );
        assert_eq!(watch.poll(), Some(StopCause::Deadline));
        flag.cancel();
        assert_eq!(
            watch.poll(),
            Some(StopCause::Deadline),
            "the latched cause is not re-ranked by a later cancellation"
        );
    }

    /// Compile-time proof that the state can be shared across evaluation workers, which
    /// the evaluation context's own `Send + Sync` proof requires of everything it holds.
    const _: fn() = || {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<GovernorState>();
        assert_send_sync::<QueryGovernors>();
        assert_send_sync::<WallDeadline>();
        assert_send_sync::<CancellationFlag>();
        fn assert_send<T: Send>() {}
        assert_send::<ItemCharge>();
    };

    /// A signal that has already latched to `cause`, for tests that need a deterministic
    /// stop without a clock.
    #[derive(Debug)]
    struct LatchedSignal(StopCause);

    impl StopSignal for LatchedSignal {
        fn poll(&self) -> Option<StopCause> {
            Some(self.0)
        }
    }

    #[test]
    fn wall_deadline_latches_once_tripped() {
        let clock = ScriptedClock::new(1_000.0);
        let deadline = WallDeadline::scripted(&clock, Duration::from_millis(50));

        assert_eq!(deadline.poll(), None, "inside the budget");
        assert!(!deadline.has_expired());

        clock.set(1_050.0);
        assert_eq!(
            deadline.poll(),
            Some(StopCause::Deadline),
            "the deadline is inclusive: reaching it expires it"
        );
        assert!(deadline.has_expired());

        // Winding the clock back inside the budget must not un-trip the deadline: a
        // governor that can un-trip would let a query resume past its deadline.
        clock.set(1_001.0);
        assert_eq!(deadline.poll(), Some(StopCause::Deadline));
        clock.set(1_000.0);
        assert_eq!(deadline.poll(), Some(StopCause::Deadline));
    }

    #[test]
    fn wall_deadline_treats_a_backwards_clock_step_as_expired() {
        let clock = ScriptedClock::new(10_000.0);
        let deadline = WallDeadline::scripted(&clock, Duration::from_secs(30));

        assert_eq!(deadline.poll(), None, "thirty seconds of budget remain");

        // A wall clock is steppable. A backwards step would make a naive
        // `now >= deadline` test un-trippable for far longer than the caller asked for,
        // so an observed rewind is treated as expiry.
        clock.set(9_999.0);
        assert_eq!(deadline.poll(), Some(StopCause::Deadline));
        assert!(deadline.has_expired());

        // And it stays expired once the clock is stepped forward again.
        clock.set(10_001.0);
        assert_eq!(deadline.poll(), Some(StopCause::Deadline));
    }

    #[test]
    fn wall_deadline_over_the_host_clock_expires_on_a_zero_budget() {
        let deadline = WallDeadline::after(Duration::ZERO);
        assert_eq!(
            deadline.poll(),
            Some(StopCause::Deadline),
            "zero is a valid, immediately-expiring budget"
        );
    }

    #[test]
    fn cancellation_flag_latches() {
        let flag = CancellationFlag::new();
        assert!(!flag.is_cancelled());
        assert_eq!(flag.poll(), None);

        let handle = flag.clone();
        handle.cancel();

        assert!(flag.is_cancelled(), "clones share one flag");
        assert_eq!(flag.poll(), Some(StopCause::Cancelled));
        // Latching: repeated polls report the same cause forever.
        assert_eq!(flag.poll(), Some(StopCause::Cancelled));
        assert_eq!(handle.poll(), Some(StopCause::Cancelled));
    }

    #[test]
    fn udf_depth_policy_can_be_set_and_removed() {
        let governors = QueryGovernors::UNBOUNDED;
        assert_eq!(governors.max_udf_depth(), None);
        assert!(!governors.is_engaged_in(ResourceDimension::UdfDepth));

        let configured = governors
            .with_fuel(1)
            .with_max_answers(2)
            .with_max_intermediate_cells(3)
            .with_max_scratch_bytes(4)
            .with_max_remote_requests(5)
            .with_stop_signal(Arc::new(CancellationFlag::new()));
        assert_eq!(configured.max_udf_depth(), None);
        assert_eq!(
            QueryGovernors::METERED.max_udf_depth(),
            Some(DEFAULT_UDF_DEPTH)
        );
        let finite = configured.with_max_udf_depth(DEFAULT_UDF_DEPTH);
        let state = GovernorState::new(&finite);
        assert_eq!(
            state.observe_peak(ResourceDimension::UdfDepth, DEFAULT_UDF_DEPTH),
            Ok(())
        );
        assert_eq!(
            state.observe_peak(ResourceDimension::UdfDepth, DEFAULT_UDF_DEPTH + 1),
            Err(TrippedGovernor::Budget {
                dimension: ResourceDimension::UdfDepth,
                limit: DEFAULT_UDF_DEPTH,
                consumed: DEFAULT_UDF_DEPTH + 1,
            })
        );
        let removed = finite.without_udf_depth_limit();
        assert_eq!(removed.max_udf_depth(), None);
        assert_eq!(
            GovernorState::new(&removed)
                .observe_peak(ResourceDimension::UdfDepth, DEFAULT_UDF_DEPTH + 1),
            Ok(())
        );
        let large = QueryGovernors::UNBOUNDED.with_max_udf_depth(u64::MAX - 1);
        assert_eq!(large.max_udf_depth(), Some(u64::MAX - 1));
        assert_eq!(
            large.caller_ceiling(ResourceDimension::UdfDepth),
            Some(u64::MAX - 1)
        );
    }

    #[test]
    fn unbounded_is_not_engaged_on_any_caller_settable_dimension() {
        let governors = QueryGovernors::UNBOUNDED;
        assert!(!governors.is_engaged());
        for dimension in CALLER_SETTABLE_DIMENSIONS {
            assert!(
                !governors.is_engaged_in(dimension),
                "{} must cost an ungoverned query nothing",
                dimension.label()
            );
        }
        // The paged tier's dimensions are configured through its own limits type, so this
        // vector leaves them unbounded and no charge site here enforces them.
        assert!(!governors.is_engaged_in(ResourceDimension::Pages));
        assert!(!governors.is_engaged_in(ResourceDimension::Bytes));

        // A deadline-only configuration engages the execution without engaging fuel, so a
        // fuel charge site stays short-circuited.
        let deadline_only =
            QueryGovernors::UNBOUNDED.with_stop_signal(Arc::new(CancellationFlag::new()));
        assert!(deadline_only.is_engaged());
        assert!(!deadline_only.is_engaged_in(ResourceDimension::Fuel));

        let fuel_only = QueryGovernors::UNBOUNDED.with_fuel(10);
        assert!(fuel_only.is_engaged());
        assert!(fuel_only.is_engaged_in(ResourceDimension::Fuel));
        assert!(!fuel_only.is_engaged_in(ResourceDimension::AnswerRows));
    }

    #[test]
    fn zero_budget_trips_immediately() {
        for dimension in CALLER_SETTABLE_DIMENSIONS {
            let governors = match dimension {
                ResourceDimension::Fuel => QueryGovernors::UNBOUNDED.with_fuel(0),
                ResourceDimension::AnswerRows => QueryGovernors::UNBOUNDED.with_max_answers(0),
                ResourceDimension::IntermediateCells => {
                    QueryGovernors::UNBOUNDED.with_max_intermediate_cells(0)
                }
                ResourceDimension::ScratchBytes => {
                    QueryGovernors::UNBOUNDED.with_max_scratch_bytes(0)
                }
                ResourceDimension::RemoteRequests => {
                    QueryGovernors::UNBOUNDED.with_max_remote_requests(0)
                }
                ResourceDimension::UdfDepth => QueryGovernors::UNBOUNDED.with_max_udf_depth(0),
                _ => panic!("unhandled caller-settable dimension: {}", dimension.label()),
            };
            let state = GovernorState::new(&governors);
            assert_eq!(
                state.charge(dimension, 1),
                Err(TrippedGovernor::Budget {
                    dimension,
                    limit: 0,
                    consumed: 1,
                }),
                "a zero ceiling on {} is valid and admits no charged work",
                dimension.label()
            );
            assert_eq!(state.tripped(), state.evidence().tripped());
            assert!(state.should_abandon());
        }
    }

    #[test]
    fn inclusive_ceiling_admits_consumption_equal_to_the_limit() {
        let state = GovernorState::new(&QueryGovernors::UNBOUNDED.with_fuel(10));

        assert_eq!(state.charge(ResourceDimension::Fuel, 6), Ok(()));
        assert_eq!(
            state.charge(ResourceDimension::Fuel, 4),
            Ok(()),
            "consumption equal to the ceiling is admitted"
        );
        assert_eq!(state.consumed_in(ResourceDimension::Fuel), 10);
        assert_eq!(state.tripped(), None);

        assert_eq!(
            state.charge(ResourceDimension::Fuel, 1),
            Err(TrippedGovernor::Budget {
                dimension: ResourceDimension::Fuel,
                limit: 10,
                consumed: 11,
            }),
            "only exceeding the ceiling trips"
        );

        // The trip is sticky: a later charge reports the same governor.
        assert_eq!(
            state.charge(ResourceDimension::AnswerRows, 1),
            Err(TrippedGovernor::Budget {
                dimension: ResourceDimension::Fuel,
                limit: 10,
                consumed: 11,
            })
        );

        let evidence = state.evidence();
        assert_eq!(evidence.consumed_in(ResourceDimension::Fuel), 11);
        assert_eq!(evidence.limit_for(ResourceDimension::Fuel), 10);
        assert!(!evidence.is_complete());
    }

    #[test]
    fn charging_saturates_instead_of_overflowing() {
        let state = GovernorState::new(&QueryGovernors::UNBOUNDED);
        assert_eq!(state.charge(ResourceDimension::Fuel, u64::MAX), Ok(()));
        assert_eq!(
            state.charge(ResourceDimension::Fuel, u64::MAX),
            Ok(()),
            "an unbounded dimension can never trip, and must never panic"
        );
        assert_eq!(state.consumed_in(ResourceDimension::Fuel), u64::MAX);
    }

    #[test]
    fn fuel_observer_counts_crossing_saturation_and_reported_replay_exactly() {
        for reported in [false, true] {
            let state = GovernorState::new(&QueryGovernors::METERED.with_fuel(1));
            let recorded = core::cell::Cell::new(0_u64);
            let record = |units| recorded.set(recorded.get() + units);
            assert!(state.charge_fuel_observed(2, reported, record).is_err());
            assert_eq!(recorded.get(), 2, "the crossing charge is consumed");
            assert!(state.charge_fuel_observed(3, reported, record).is_err());
            assert_eq!(recorded.get(), if reported { 5 } else { 2 });
            assert_eq!(recorded.get(), state.consumed_in(ResourceDimension::Fuel));
        }
        let state = GovernorState::new(&QueryGovernors::METERED);
        let recorded = core::cell::Cell::new(0_u64);
        let record = |units| recorded.set(recorded.get() + units);
        // METERED uses MAX - 1 to keep the dimension engaged. Replayed work
        // still saturates after that crossing, without recording another unit.
        assert!(state.charge_fuel_observed(u64::MAX, true, record).is_err());
        assert!(state.charge_fuel_observed(1, true, record).is_err());
        assert_eq!(
            recorded.get(),
            u64::MAX,
            "only the actual increment is recorded"
        );
        assert_eq!(recorded.get(), state.consumed_in(ResourceDimension::Fuel));
        let unbounded = GovernorState::new(&QueryGovernors::UNBOUNDED);
        assert_eq!(
            unbounded.charge_fuel_observed(1, false, |_| panic!("fuel is disengaged")),
            Ok(())
        );
    }

    #[test]
    fn peak_dimension_uses_maximum_not_running_sum() {
        let state = GovernorState::new(&QueryGovernors::UNBOUNDED.with_max_intermediate_cells(10));

        assert_eq!(
            state.observe_peak(ResourceDimension::IntermediateCells, 6),
            Ok(())
        );
        assert_eq!(
            state.observe_peak(ResourceDimension::IntermediateCells, 7),
            Ok(()),
            "6 + 7 would exceed the ceiling, but the maximum single observation is 7"
        );
        assert_eq!(state.consumed_in(ResourceDimension::IntermediateCells), 7);
        assert_eq!(
            state.observe_peak(ResourceDimension::IntermediateCells, 10),
            Ok(()),
            "an observation equal to the ceiling is admitted"
        );
        assert_eq!(state.consumed_in(ResourceDimension::IntermediateCells), 10);

        assert_eq!(
            state.observe_peak(ResourceDimension::IntermediateCells, 11),
            Err(TrippedGovernor::Budget {
                dimension: ResourceDimension::IntermediateCells,
                limit: 10,
                consumed: 11,
            })
        );
        assert_eq!(
            state
                .evidence()
                .consumed_in(ResourceDimension::IntermediateCells),
            11
        );
    }

    #[test]
    fn commit_ordered_items_returns_the_same_index_regardless_of_worker_completion_order() {
        // Six input items of four fuel each, against a ceiling of eleven: the running
        // total crosses at item index 2 (4, 8, 12). Each item also committed one output
        // row, so the certified prefix is the two rows produced before the crossing.
        let item_fuel = [4_u64; 6];
        let expected = Some((
            2,
            2,
            TrippedGovernor::Budget {
                dimension: ResourceDimension::Fuel,
                limit: 11,
                consumed: 12,
            },
        ));

        let build = |order: &[usize]| {
            // Fill the indexed slots in the given "completion order", exactly as a
            // pool whose threads finish in any order would: the slot index is the item's position in the
            // source, never the order the worker holding it finished in.
            let mut ledger = vec![ItemCharge::default(); item_fuel.len()];
            for &slot in order {
                ledger[slot] = ItemCharge {
                    fuel: item_fuel[slot],
                    committed: 1,
                };
            }
            ledger
        };

        let in_order: Vec<usize> = (0..item_fuel.len()).collect();
        let reversed: Vec<usize> = (0..item_fuel.len()).rev().collect();
        let interleaved = vec![3, 0, 5, 2, 4, 1];

        for order in [&in_order, &reversed, &interleaved] {
            let state = GovernorState::new(&QueryGovernors::UNBOUNDED.with_fuel(11));
            assert_eq!(
                state.commit_ordered_items(&build(order)),
                expected,
                "the trip point is a function of the item index, not of completion order"
            );
            // Items after the crossing are not folded in, so the reported cost reflects
            // exactly the prefix that was certified.
            assert_eq!(state.consumed_in(ResourceDimension::Fuel), 12);
        }

        // Concurrently produced records reach the same answer: production order is
        // irrelevant because the fold reads the slice by index.
        let state = GovernorState::new(&QueryGovernors::UNBOUNDED.with_fuel(11));
        let produced: Vec<ItemCharge> = std::thread::scope(|scope| {
            let handles: Vec<_> = reversed
                .iter()
                .map(|&slot| scope.spawn(move || (slot, item_fuel[slot])))
                .collect();
            let mut ledger = vec![ItemCharge::default(); item_fuel.len()];
            for handle in handles {
                let (slot, fuel) = handle.join().expect("worker did not panic");
                ledger[slot] = ItemCharge { fuel, committed: 1 };
            }
            ledger
        });
        assert_eq!(state.commit_ordered_items(&produced), expected);
    }

    #[test]
    fn commit_ordered_items_reports_no_crossing_when_the_whole_fold_fits() {
        let state = GovernorState::new(&QueryGovernors::UNBOUNDED.with_fuel(12));
        let ledger: Vec<ItemCharge> = (0..3)
            .map(|_| ItemCharge {
                fuel: 4,
                committed: 2,
            })
            .collect();

        assert_eq!(state.commit_ordered_items(&ledger), None);
        assert_eq!(state.consumed_in(ResourceDimension::Fuel), 12);
        assert!(state.evidence().is_complete());
    }

    #[test]
    fn commit_ordered_items_charges_nothing_beyond_the_certified_prefix() {
        // A ceiling of one, and three items of one fuel each. The first item is admitted
        // (the ceiling is inclusive), the second crosses it — and the third is never
        // charged at all, because its work is not part of what the caller receives.
        let state = GovernorState::new(&QueryGovernors::UNBOUNDED.with_fuel(1));
        let ledger = vec![
            ItemCharge {
                fuel: 1,
                committed: 3,
            },
            ItemCharge {
                fuel: 1,
                committed: 7,
            },
            ItemCharge {
                fuel: 9_000,
                committed: 11,
            },
        ];

        assert_eq!(
            state.commit_ordered_items(&ledger),
            Some((
                1,
                3,
                TrippedGovernor::Budget {
                    dimension: ResourceDimension::Fuel,
                    limit: 1,
                    consumed: 2,
                }
            )),
            "the certified prefix is the rows the items before the crossing committed"
        );
        assert_eq!(
            state.consumed_in(ResourceDimension::Fuel),
            2,
            "the item after the crossing must not be charged"
        );
    }

    #[test]
    fn precedence_prefers_the_stop_signal_over_a_simultaneous_fuel_trip() {
        let governors = QueryGovernors::UNBOUNDED
            .with_fuel(0)
            .with_stop_signal(Arc::new(LatchedSignal(StopCause::Cancelled)));
        let state = GovernorState::new(&governors);

        // Both conditions are true at this charge point: fuel would cross its zero
        // ceiling, and the stop signal has already fired.
        assert_eq!(
            state.charge(ResourceDimension::Fuel, 1),
            Err(TrippedGovernor::Stopped {
                cause: StopCause::Cancelled
            }),
            "the stop signal outranks a simultaneous budget crossing"
        );
        assert_eq!(
            state.evidence().tripped(),
            Some(TrippedGovernor::Stopped {
                cause: StopCause::Cancelled
            })
        );

        // A deadline loses to a cancellation, and both outrank every budget.
        let deadline_state = GovernorState::new(
            &QueryGovernors::UNBOUNDED
                .with_fuel(0)
                .with_stop_signal(Arc::new(LatchedSignal(StopCause::Deadline))),
        );
        assert_eq!(
            deadline_state.charge(ResourceDimension::Fuel, 1),
            Err(TrippedGovernor::Stopped {
                cause: StopCause::Deadline
            })
        );

        assert_eq!(
            resolve_precedence([
                TrippedGovernor::Stopped {
                    cause: StopCause::Deadline
                },
                TrippedGovernor::Stopped {
                    cause: StopCause::Cancelled
                },
            ]),
            Some(TrippedGovernor::Stopped {
                cause: StopCause::Cancelled
            })
        );
        assert_eq!(resolve_precedence([]), None);
    }

    #[test]
    fn resolution_follows_the_kernel_precedence_order() {
        // The order itself is pinned beside the type in the kernel vocabulary; what is
        // this crate's business is that resolution actually honours it, and that an empty
        // candidate set is not a trip.
        for &dimension in ResourceDimension::ALL {
            let budget = TrippedGovernor::Budget {
                dimension,
                limit: 0,
                consumed: 1,
            };
            for cause in [StopCause::Cancelled, StopCause::Deadline] {
                let stopped = TrippedGovernor::Stopped { cause };
                assert_eq!(
                    resolve_precedence([budget, stopped]),
                    Some(stopped),
                    "{} must lose to {}",
                    dimension.label(),
                    cause.label()
                );
                assert_eq!(
                    resolve_precedence([stopped, budget]),
                    Some(stopped),
                    "resolution must not depend on the order candidates are supplied in"
                );
            }
        }
        assert_eq!(resolve_precedence([]), None);

        // Budget against budget, too: the allocation ceiling defends the failure mode
        // there is no recovering from, so it outranks every other ceiling when several
        // are true at one charge point.
        let cells = TrippedGovernor::Budget {
            dimension: ResourceDimension::IntermediateCells,
            limit: 1,
            consumed: 9,
        };
        for &dimension in ResourceDimension::ALL {
            if dimension == ResourceDimension::IntermediateCells {
                continue;
            }
            let other = TrippedGovernor::Budget {
                dimension,
                limit: 1,
                consumed: 9,
            };
            assert_eq!(resolve_precedence([other, cells]), Some(cells));
            assert_eq!(resolve_precedence([cells, other]), Some(cells));
        }
    }

    #[test]
    fn the_stop_signal_is_polled_on_the_fuel_interval() {
        let flag = CancellationFlag::new();
        let state =
            GovernorState::new(&QueryGovernors::UNBOUNDED.with_stop_signal(Arc::new(flag.clone())));

        // Fuel is unbounded, so nothing but the signal can stop this execution.
        for _ in 0..STOP_POLL_FUEL {
            assert_eq!(state.charge(ResourceDimension::Fuel, 1), Ok(()));
        }
        assert_eq!(state.tripped(), None);

        flag.cancel();
        let mut charged = 0_u64;
        let tripped = loop {
            match state.charge(ResourceDimension::Fuel, 1) {
                Ok(()) => charged += 1,
                Err(tripped) => break tripped,
            }
            assert!(
                charged <= STOP_POLL_FUEL,
                "a latched signal must be observed within one poll interval"
            );
        };
        assert_eq!(
            tripped,
            TrippedGovernor::Stopped {
                cause: StopCause::Cancelled
            }
        );
        assert!(state.should_abandon());
    }

    #[test]
    fn an_unpolled_stop_signal_costs_an_ungoverned_execution_nothing() {
        // No signal attached: the fuel interval check never reaches a poll, and an
        // unbounded execution never trips however much it charges.
        let state = GovernorState::new(&QueryGovernors::UNBOUNDED);
        for _ in 0..(STOP_POLL_FUEL * 2) {
            assert_eq!(state.charge(ResourceDimension::Fuel, 1), Ok(()));
        }
        assert_eq!(state.poll_stop(), None);
        assert!(!state.should_abandon());
        assert!(state.evidence().is_complete());
        assert_eq!(
            state.evidence().consumed_in(ResourceDimension::Fuel),
            STOP_POLL_FUEL * 2,
            "consumption is reported on the complete path so a caller can size a budget"
        );
    }

    #[test]
    fn poll_stop_latches_the_cause_into_the_evidence() {
        let flag = CancellationFlag::new();
        let state =
            GovernorState::new(&QueryGovernors::UNBOUNDED.with_stop_signal(Arc::new(flag.clone())));
        assert_eq!(state.poll_stop(), None);

        flag.cancel();
        assert_eq!(state.poll_stop(), Some(StopCause::Cancelled));
        assert_eq!(
            state.tripped(),
            Some(TrippedGovernor::Stopped {
                cause: StopCause::Cancelled
            })
        );
        assert_eq!(state.poll_stop(), Some(StopCause::Cancelled));
    }

    #[test]
    fn an_empty_item_charge_records_nothing_and_commits_nothing() {
        // A chunk worker fills its ledger by index, so an item a worker never reached
        // leaves the default record behind. That record must be inert in the fold: it
        // charges nothing and it certifies no rows, so a hole in a ledger can never
        // manufacture budget or manufacture answers.
        let empty = ItemCharge::default();
        assert_eq!(empty.fuel, 0);
        assert_eq!(empty.committed, 0);

        let state = GovernorState::new(&QueryGovernors::UNBOUNDED.with_fuel(0));
        assert_eq!(
            state.commit_ordered_items(&[empty, empty]),
            None,
            "a zero charge cannot cross even a zero ceiling, which is inclusive"
        );
        assert_eq!(state.consumed_in(ResourceDimension::Fuel), 0);
    }

    #[test]
    fn profile_digest_changes_when_the_charge_schedule_changes() {
        let pinned = schedule_digest(
            GOVERNOR_PROFILE_ID,
            GOVERNOR_PROFILE_VERSION,
            &CHARGE_SCHEDULE,
        );
        assert_eq!(
            *GOVERNOR_PROFILE_DIGEST, pinned,
            "the published digest is derived from the shipped table"
        );
        assert_eq!(GOVERNOR_PROFILE_VERSION, 31);
        assert_eq!(CHARGE_SCHEDULE[17], ("native-function-work", 1));
        let historical = &CHARGE_SCHEDULE[..17];
        assert_eq!(
            schedule_digest(GOVERNOR_PROFILE_ID, 13, historical),
            "7c3c1ce57ec4606ab0585912dcc5be6549fa4a2b282227727b3ebc17141e6f70",
            "the historical v13 identity pins the unchanged charge table"
        );
        assert_ne!(
            schedule_digest(GOVERNOR_PROFILE_ID, 13, historical),
            pinned,
            "binary-limb charging cannot reuse the v13 receipt identity"
        );
        assert_ne!(
            schedule_digest(GOVERNOR_PROFILE_ID, 14, historical),
            pinned,
            "binary-limb charging cannot reuse the v14 receipt identity"
        );
        assert_eq!(
            schedule_digest(GOVERNOR_PROFILE_ID, 15, historical),
            "34f3ed243e70e82eb473de8a264af5a712ccab053c48bc4be286f1c7293071a1",
            "the evidence-preserving EXISTS profile keeps its published v15 identity"
        );
        assert_eq!(pinned.len(), 64, "lowercase-hex SHA-256");
        assert!(
            pinned
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        );

        // A changed cost cannot keep the old identity.
        let mut recosted = CHARGE_SCHEDULE;
        recosted[0].1 += 1;
        assert_ne!(
            schedule_digest(GOVERNOR_PROFILE_ID, GOVERNOR_PROFILE_VERSION, &recosted),
            pinned
        );

        // Nor can a renamed charge point.
        let mut relabelled = CHARGE_SCHEDULE;
        relabelled[3].0 = "path-frontier-expansion-v2";
        assert_ne!(
            schedule_digest(GOVERNOR_PROFILE_ID, GOVERNOR_PROFILE_VERSION, &relabelled),
            pinned
        );

        // Nor can a reordered table, a dropped entry, or an added one.
        let mut reordered = CHARGE_SCHEDULE;
        reordered.swap(0, 1);
        assert_ne!(
            schedule_digest(GOVERNOR_PROFILE_ID, GOVERNOR_PROFILE_VERSION, &reordered),
            pinned
        );
        assert_ne!(
            schedule_digest(
                GOVERNOR_PROFILE_ID,
                GOVERNOR_PROFILE_VERSION,
                &CHARGE_SCHEDULE[..CHARGE_SCHEDULE.len() - 1]
            ),
            pinned
        );

        // And the identity is bound to the profile name and version too.
        assert_ne!(
            schedule_digest(
                "purrdf-other-governors",
                GOVERNOR_PROFILE_VERSION,
                &CHARGE_SCHEDULE
            ),
            pinned
        );
        assert_ne!(
            schedule_digest(
                GOVERNOR_PROFILE_ID,
                GOVERNOR_PROFILE_VERSION + 1,
                &CHARGE_SCHEDULE
            ),
            pinned
        );
    }

    #[test]
    fn the_charge_schedule_is_the_single_source_of_labels_and_costs() {
        assert_eq!(ChargePoint::ALL.len(), CHARGE_SCHEDULE.len());
        for (point, &(label, cost)) in ChargePoint::ALL.iter().zip(CHARGE_SCHEDULE.iter()) {
            assert_eq!(point.label(), label);
            assert_eq!(point.cost(), cost);
            assert_eq!(point.to_string(), label);
        }

        let mut labels: Vec<&str> = CHARGE_SCHEDULE.iter().map(|&(label, _)| label).collect();
        labels.sort_unstable();
        labels.dedup();
        assert_eq!(
            labels.len(),
            CHARGE_SCHEDULE.len(),
            "duplicate labels would make the ledger ambiguous"
        );
        for label in labels {
            assert!(
                !label.contains('\t') && !label.contains('\n'),
                "a label containing an encoding separator would make the digest ambiguous"
            );
        }
    }

    #[test]
    fn charging_a_schedule_point_spends_its_pinned_cost() {
        let state = GovernorState::new(&QueryGovernors::UNBOUNDED.with_fuel(2));
        assert_eq!(state.charge_point(ChargePoint::AlgebraNodeEntry), Ok(()));
        assert_eq!(state.charge_point(ChargePoint::CommittedOutputRow), Ok(()));
        assert_eq!(state.consumed_in(ResourceDimension::Fuel), 2);
        assert_eq!(
            state.charge_point(ChargePoint::BgpCandidateQuad),
            Err(TrippedGovernor::Budget {
                dimension: ResourceDimension::Fuel,
                limit: 2,
                consumed: 3,
            })
        );
    }

    /// The pinned corpus digest is DERIVED here, from the corpus's freeze manifest, and
    /// compared — never merely inspected for shape.
    ///
    /// A well-formedness check alone (64 lowercase hex bytes) is satisfied by any hash of
    /// anything, including a hash of nothing. It would let the constant a consumer pins
    /// drift away from the corpus it names while staying green, which is the one failure
    /// this value exists to make impossible: a consumer pinning a stale digest would be
    /// validating against evidence it never agreed to.
    ///
    /// The preimage is the freeze manifest rather than a bespoke traversal, so a consumer
    /// reproduces it with one `sha256sum` and without running any of this crate's code.
    /// `scripts/check-corpus-frozen.py` maintains that manifest and covers every payload
    /// byte of the corpus, so the chain from these 64 characters to the corpus bytes is
    /// complete and independently checkable at both links.
    #[test]
    fn the_corpus_digest_is_a_well_formed_reproducible_sha256() {
        assert_eq!(GOVERNOR_CORPUS_DIGEST.len(), 64);
        assert!(
            GOVERNOR_CORPUS_DIGEST
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        );

        let manifest = purrdf_testkit::paths::workspace_root!()
            .join("scripts/conformance-frozen/vectors-sparql-governors.sha256");
        let bytes = std::fs::read(&manifest).expect("the corpus freeze manifest must exist");
        let hex = purrdf_hash::hex::encode(&Sha256::digest(&bytes));
        assert_eq!(
            GOVERNOR_CORPUS_DIGEST, hex,
            "the frozen corpus at vectors/sparql-governors/ changed without \
             GOVERNOR_CORPUS_DIGEST being re-pinned in the same commit"
        );
    }

    #[test]
    fn the_stop_poll_interval_shares_no_factor_with_a_natural_ceiling() {
        assert_eq!(STOP_POLL_FUEL, 4093);
        assert!(!STOP_POLL_FUEL.is_power_of_two());
        assert!(
            (2..STOP_POLL_FUEL).all(|factor| {
                factor * factor > STOP_POLL_FUEL || !STOP_POLL_FUEL.is_multiple_of(factor)
            }),
            "a prime interval cannot divide, or be divided by, a caller's round ceiling"
        );
        for ceiling in [10_u64, 100, 1_000, 1_000_000, 1_024, 4_096, 65_536] {
            assert_ne!(ceiling % STOP_POLL_FUEL, 0);
            assert_ne!(STOP_POLL_FUEL % ceiling, 0);
        }
    }

    #[test]
    fn every_dimension_has_its_own_counter_slot() {
        // Charging one dimension must not move another's counter.
        let state = GovernorState::new(&QueryGovernors::UNBOUNDED);
        state
            .charge(ResourceDimension::ScratchBytes, 7)
            .expect("unbounded");
        for &dimension in ResourceDimension::ALL {
            let expected = u64::from(dimension == ResourceDimension::ScratchBytes) * 7;
            assert_eq!(
                state.consumed_in(dimension),
                expected,
                "{} was disturbed by a charge on another dimension",
                dimension.label()
            );
        }
    }

    #[test]
    fn state_is_built_fresh_per_execution_and_never_carries_consumption_over() {
        let governors = QueryGovernors::UNBOUNDED.with_fuel(4);

        let first = GovernorState::new(&governors);
        assert_eq!(first.charge(ResourceDimension::Fuel, 4), Ok(()));
        assert_eq!(first.consumed_in(ResourceDimension::Fuel), 4);

        let second = GovernorState::new(&governors);
        assert_eq!(
            second.consumed_in(ResourceDimension::Fuel),
            0,
            "a fresh state starts a fresh budget"
        );
        assert_eq!(second.charge(ResourceDimension::Fuel, 4), Ok(()));
        assert_eq!(second.tripped(), None);
    }
}
