// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The plan value: pure, inspectable, editable and serializable data.
//!
//! A plan records everything the planner decided — which request terms it
//! bound, which producers it selected or rejected and why, the depth of every
//! stratum, the statistics it was planned against, and both registry
//! identities. It is a value rather than a reporting obligation, so a caller
//! can inspect or correct it term by term.
//!
//! What it does **not** record is how those strata will be weighted against each
//! other. That is a [`FusionProfile`](crate::FusionProfile), chosen at `fuse`
//! time and deliberately not a planning input (§8 of the design record), so a
//! plan carrying a second weight map could only ever be a number no fusion
//! reads — and a plan identity sensitive to it.
//!
//! The same property makes a plan untrusted input: a value that can be edited
//! can be edited wrongly, and one that can be deserialized can be forged. The
//! pipeline therefore admits plans at a later `compile` stage; this module
//! defines the value and its canonical, versioned, domain-separated identity.
//!
//! # A plan records where it came from
//!
//! One of the two registry identities a plan carries — the live instance id —
//! is a process-lifetime counter, so it is meaningful only inside the process
//! that minted it. A plan that crossed a process boundary carries a number that
//! names no live registry, and a number that names no live registry is
//! indistinguishable, by inspection, from one that names a *different* live
//! registry. Those two cases must be admitted on different terms, so the plan
//! records which it is in [`PlanOrigin`] rather than leaving admission to guess.

use std::collections::{BTreeMap, BTreeSet};

use purrdf_core::{FastHasher, FastMap};
use purrdf_sparql_eval::RegistryId;
use purrdf_text::Fixed;

use crate::canonical::{Reader, Writer};
use crate::error::{CanonicalSection, PlanError, StatisticsDimension};
use crate::fuse::TopK;
use crate::id::{PLAN_VERSION, PlanId};
use crate::iri::{Iri, Term};
use crate::request::{Metric, ReadBound, RequestTerm};

// Canonical discriminators. One tag space per enum, never reused.
//
// A tag space grows forward-compatibly and does **not** move
// [`PLAN_VERSION`](crate::PLAN_VERSION) with it. The version exists to stop
// bytes being reinterpreted under a layout they were not written for, and
// appending a discriminator reinterprets nothing: every previously-written tag
// keeps its number and its encoding, so an old plan's canonical bytes — and
// therefore its [`PlanId`] — are unchanged, and a build that meets a tag it does
// not know refuses it by name with [`PlanError::InvalidTag`] rather than reading
// it as something else. Bumping the version instead would refuse every plan
// already issued, in order to protect against a misreading that cannot occur.
const TERM_LEXICAL: u8 = 0;
const TERM_VECTOR: u8 = 1;
const TERM_SPATIAL: u8 = 2;
const TERM_ENTITY_SEED: u8 = 3;
const TERM_TEMPORAL: u8 = 4;
const TERM_NUMERIC_RANGE: u8 = 5;

const METRIC_COSINE: u8 = 0;
const METRIC_DOT: u8 = 1;
const METRIC_EUCLIDEAN: u8 = 2;

const DECISION_SELECTED: u8 = 0;
const DECISION_REJECTED: u8 = 1;

const REJECT_NOT_RANKED: u8 = 0;
const REJECT_NO_ACCEPTED_TERM: u8 = 1;
const REJECT_DEPTH_EXCEEDED: u8 = 2;
const REJECT_UNSATISFIED_CONSTRAINT: u8 = 3;

const BOUND_COMPLETE: u8 = 0;
const BOUND_BOUNDED: u8 = 1;
const BOUND_CALLER_ORDERED: u8 = 2;

const UNSERVED_NO_PRODUCER_ACCEPTS: u8 = 0;
const UNSERVED_EVERY_ACCEPTING_PRODUCER_REJECTED: u8 = 1;
const UNSERVED_UNBOUND: u8 = 2;
const UNSERVED_ACCEPTED_WITHOUT_PLACEMENT: u8 = 3;

// There is no presence discriminator here. Absence is spelled once, by the
// `option_*` helpers on [`Writer`](crate::canonical::Writer) and
// [`Reader`](crate::canonical::Reader), and every optional field in this module
// goes through them. A second pair of constants matching those helpers byte for
// byte would be one edit away from not matching them, and the encoding would
// then spell "present" two ways while claiming to spell it one.

/// Where a plan value came from, and therefore which of the two registry
/// identities admission can hold it to.
///
/// [`Plan::registry_instance_id`] is a
/// [`RegistryId`](purrdf_sparql_eval::RegistryId): a monotonic counter that is
/// unique among the registries built during **one** process's lifetime, and
/// meaningless outside it. So the same stored number means two different things:
///
/// * in the process that planned it, it names a registry admission can compare
///   against, and a mismatch is a real refusal — two registries that declare
///   byte-identical contents can still register one IRI to two implementations
///   that answer differently, and the instance id is the only value that sees
///   that difference;
/// * in any other process, it names nothing at all, and comparing it against a
///   freshly minted counter refuses every plan that was ever serialized.
///
/// Nothing in the number itself distinguishes those two cases, so the plan
/// records which it is. A [`Deserialized`](Self::Deserialized) plan is admitted
/// against [`Plan::registry_content_fingerprint`] — the durable,
/// instance-independent digest of the registry's declared contents — which is
/// the strongest claim a plan that crossed a process boundary can make.
///
/// # It is data, like every other field
///
/// Origin is public and editable, exactly like the rest of the plan, and
/// admission treats it as untrusted input like the rest of the plan. Editing it
/// never removes a check: it only chooses which of the two registry identities
/// the plan is held to, and both are checked against the live environment.
/// Marking a decoded plan [`SameProcess`](Self::SameProcess) makes admission
/// *stricter* (the instance must now match); marking a fresh plan
/// [`Deserialized`](Self::Deserialized) leaves it held to the content
/// fingerprint, which is the same bar every serialized plan clears.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PlanOrigin {
    /// The plan was produced in this process — by [`plan`](crate::plan), or by
    /// a caller building one by hand against a live registry — so
    /// [`Plan::registry_instance_id`] names a registry this process minted and
    /// admission holds the plan to that exact instance.
    SameProcess,
    /// The plan was reconstructed from bytes, by
    /// [`Plan::from_canonical_bytes`] or [`Plan::from_json`], so
    /// [`Plan::registry_instance_id`] is a counter value from some other
    /// process and admission holds the plan to
    /// [`Plan::registry_content_fingerprint`] instead.
    ///
    /// This is the default because it is what every decode path produces: the
    /// JSON form does not carry an origin, so a plan read from it takes
    /// [`Default`], and a decoded plan is precisely the case that must not be held to a counter it
    /// cannot have minted.
    #[default]
    Deserialized,
}

/// A producer's binding of one selection of a request term.
///
/// The binding names the registered producer IRI, the stratum it emits under,
/// and which request terms (by index into [`Plan::request_terms`]) it was given.
/// It carries no function pointer, no trait object and no `TermId`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProducerBinding {
    /// The registered producer IRI, byte-exact.
    pub producer: String,
    /// The caller-supplied stratum label the producer emits under.
    pub stratum: Iri,
    /// Indices into [`Plan::request_terms`] this producer was bound to.
    pub request_terms: Vec<u32>,
}

/// Why a producer was not selected for a plan.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RejectionReason {
    /// The producer declares no ranked capability.
    NotRanked,
    /// No request term matched any shape the producer accepts.
    NoAcceptedTerm,
    /// The producer was omitted because a depth bound excluded it.
    DepthExceeded,
    /// A registry-declared constraint the producer requires was not satisfied.
    ///
    /// A producer that declares no access mode at all lands here: it admits no
    /// invocation, so placement cannot render one. A producer that declares an
    /// access mode promising **zero rows** does not — that is a measurement of its
    /// data, not a refusal of its own invocation, so it is selected like any other
    /// and planned at the floored depth of one, where it reads and reports its own
    /// emptiness. "Declared nothing" and "declared zero" are different facts and
    /// only the first is a rejection.
    UnsatisfiedConstraint,
}

/// The planner's decision for one producer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProducerDecision {
    /// The producer was selected and bound.
    Selected {
        /// The registered producer IRI.
        producer: String,
        /// The stratum it was selected under.
        stratum: Iri,
    },
    /// The producer was rejected, with a reason.
    Rejected {
        /// The registered producer IRI.
        producer: String,
        /// Why it was not selected.
        reason: RejectionReason,
    },
}

/// Why one request term reached no producer at all.
///
/// [`RejectionReason`] answers the question per **producer**: this producer was
/// not selected, and here is the dimension that refused it. That is a different
/// question from the one a caller asks about its own request, which is per
/// **term**: I asked for this, did anything answer it? A request whose every
/// producer is accounted for can still carry a term nothing was ever going to
/// serve, and a term that reached nothing must be visible as exactly that rather
/// than as a quiet omission — the request lattice deliberately carries modalities
/// ahead of the producers that answer them, which is honest only when an
/// unanswered one says so.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UnservedReason {
    /// No registered producer declares a shape that accepts this term, so
    /// nothing was ever a candidate for it. This is the armed-but-unserved
    /// modality: the request lattice can express the term and this registry has
    /// nobody who takes it.
    NoProducerAccepts,
    /// Some producer's declaration accepts this term's shape, but every producer
    /// that accepted it was rejected before selection — because it could not be
    /// invoked, or because it declares no ranked capability at all. The
    /// producer's own dimension is in
    /// [`Plan::producer_decisions`](Plan::producer_decisions).
    EveryAcceptingProducerRejected,
    /// Some producer's declaration accepts this term's shape, and the
    /// alternative that matched it declares **no placement** — so the producer
    /// would be invoked with none of the term written into its arguments.
    ///
    /// This is the distinction between a producer that *matches* a term and one
    /// that *receives* it. A declaration is entitled to accept a shape it wants
    /// matched but not written: such a producer ranks within its stratum without
    /// reading this term, and it is selected and emitted like any other. What it
    /// does not do is serve the term, so the term is reported here rather than
    /// recorded as bound — an empty
    /// [`Plan::unserved_terms`](Plan::unserved_terms) means every term reached a
    /// producer *with its content*, and a term whose content reached nothing
    /// cannot be one of them.
    ///
    /// Which producer matched it is in
    /// [`Plan::producer_decisions`](Plan::producer_decisions) and
    /// [`Plan::producer_bindings`](Plan::producer_bindings), the same place
    /// [`Self::EveryAcceptingProducerRejected`] sends a reader for the same
    /// reason: this value is per term, and naming a producer in it would make
    /// one term's evidence depend on which of several producers was named.
    AcceptedWithoutPlacement,
    /// The plan routes this term to no producer and records no reason of its
    /// own for that.
    ///
    /// The planner always records one of the reasons above, so this is reached
    /// only by a plan that was hand-built or edited — legitimately, since
    /// narrowing a producer the registry does not declare mandatory is allowed.
    /// The term is still named rather than dropped: the evidence a caller reads
    /// says what the plan it actually ran supports, never what an earlier
    /// version of that plan said.
    Unbound,
}

/// One request term that reached no producer, and why.
///
/// `request_term` indexes [`Plan::request_terms`], which is the request in the
/// caller's own order, so a caller reads the evidence straight back onto the
/// term it wrote.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct UnservedTerm {
    /// The index into [`Plan::request_terms`] of the term nothing served.
    pub request_term: u32,
    /// Why nothing served it.
    pub reason: UnservedReason,
}

impl thin_rust_error::StructuredError for UnservedTerm {
    thin_rust_error::error_visit! {
        @record self { request_term, reason } => "retrieval-unserved-term" {
            "request_term" => Unsigned(u128::from(self.request_term)),
            "reason" => Record(&self.reason)
        }
    }
}

impl thin_rust_error::StructuredError for UnservedReason {
    thin_rust_error::error_visit! {
        NoProducerAccepts => "retrieval-no-producer-accepts" {},
        EveryAcceptingProducerRejected => "retrieval-every-accepting-producer-rejected" {},
        AcceptedWithoutPlacement => "retrieval-accepted-without-placement" {},
        Unbound => "retrieval-unbound" {},
    }
}

impl thin_rust_error::StructuredError for ProducerBinding {
    thin_rust_error::error_visit! {
        @record self { producer, stratum, request_terms } => "retrieval-producer-binding" {
            "producer" => Text(&self.producer),
            "stratum" => Identifier(self.stratum.as_str()),
            "request_terms" => List(self.request_terms.iter().map(|value| thin_rust_error::ErrorValue::Unsigned(u128::from(*value))))
        }
    }
}

impl thin_rust_error::StructuredError for ProducerDecision {
    thin_rust_error::error_visit! {
        Selected { producer, stratum } => "retrieval-producer-selected" {
            "producer" => Text(producer), "stratum" => Identifier(stratum.as_str())
        },
        Rejected { producer, reason } => "retrieval-producer-rejected" {
            "producer" => Text(producer), "reason" => Record(reason)
        },
    }
}

impl thin_rust_error::StructuredError for RejectionReason {
    thin_rust_error::error_visit! {
        NotRanked => "retrieval-rejection-not-ranked" {},
        NoAcceptedTerm => "retrieval-rejection-no-accepted-term" {},
        DepthExceeded => "retrieval-rejection-depth-exceeded" {},
        UnsatisfiedConstraint => "retrieval-rejection-unsatisfied-constraint" {},
    }
}

/// Everything one stratum's planned depth was derived from.
///
/// # Why a plan records this
///
/// A depth is a claim about how deep a read may go, and a claim a reader cannot
/// check is a claim a reader must take on trust. These fields are the *arguments*
/// to [`depth_from`](crate::depth_from), the one function that derives a depth —
/// so recording them makes [`Plan::certify`] able to recompute the number beside
/// them and refuse a plan whose depth does not follow from its own inputs.
///
/// That framing is also what keeps the record honest as the derivation grows:
/// `depth_from` takes nothing but a `DepthInputs`, so **an input that is not
/// recorded here cannot be an input at all**. A leg that goes unrecorded is a
/// compile error rather than a plan that silently under-explains itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DepthInputs {
    /// The registry's declared row bound for this stratum, read at the mode the
    /// producer will actually be invoked under.
    ///
    /// [`u64::MAX`] is the genuinely unbounded declaration — more rows than any
    /// read can reach — and is the one value that skips the selectivity step
    /// below, because a fraction of an unmeasured total is not a measurement.
    pub declared: u64,
    /// The cardinality the statistics provider reported, or `None` when it
    /// reported none.
    ///
    /// Absent is not zero. Zero is a measurement — "the provider counted no
    /// rows" — and it narrows the bound before any ratio applies; absence is the
    /// provider declining to answer, and it leaves the declaration standing.
    pub cardinality: Option<u64>,
    /// The aggregate selectivity **that was applied**, in parts per million, or
    /// `None` when none was.
    ///
    /// This is the number the depth was actually derived from, never one
    /// recomputed beside it. The distinction is load-bearing: an unbounded
    /// stratum never reaches the selectivity step at all, so a provider may well
    /// report a selectivity for it that bounded nothing — and recording that
    /// value here would describe a derivation that did not happen.
    pub selectivity_ppm: Option<u64>,
    /// The strictly ascending request-term indices whose reported selectivity
    /// contributed to [`Self::selectivity_ppm`]. Empty when none did.
    ///
    /// The aggregate is a **sum** over the terms a provider answered for, so the
    /// sum alone does not say which terms those were: a provider that moved a
    /// selectivity from one term to another at an unchanged total would leave an
    /// identical record, and the move — which is a different statement about the
    /// data — would be undetectable. Recording the domain makes the aggregate's
    /// derivation as checkable as the depth's.
    ///
    /// Checkable is meant literally, and both halves of the law are enforced on
    /// the untrusted paths. The order and the distinctness are decidable from the
    /// run alone, so a document breaking either is refused at the decoder, as
    /// [`PlanError::NonAscendingSelectivityTerms`] and
    /// [`PlanError::DuplicateSelectivityTerm`]. That the indices address this
    /// plan's own request is decidable only against
    /// [`Plan::request_terms`](Plan::request_terms), so it is
    /// [`Plan::certify`]'s, as [`PlanError::SelectivityTermOutOfRange`].
    pub selectivity_terms: Vec<u32>,
    /// The request's licensed row prefix, or `None` when the registry's own
    /// bound stood.
    ///
    /// Recorded separately from [`Plan::read_bound`] because they answer
    /// different questions. The read bound is what the caller *asked for*; this
    /// is whether the declarations let that number bound this stratum. A plan
    /// carrying only the first records a depth whose derivation cannot be
    /// reconstructed whenever the answer was "no".
    pub licensed_prefix: Option<u64>,
}

/// Which recorded input bound a stratum's depth.
///
/// Returned by [`Plan::explain_depth`]. The variants are the legs of
/// [`depth_from`](crate::depth_from) in the order that function applies them, so
/// the answer names the constraint that actually bound the number rather than
/// the first one that could have.
///
/// # The classification is closed, deliberately
///
/// Closed rather than `#[non_exhaustive]`, for the reason
/// [`RequestTerm`](crate::RequestTerm) and
/// [`EmbeddingError`](crate::EmbeddingError) are: what a caller gets when a
/// variant is added later is an exhaustive `match` that stops compiling, which
/// is exactly the signal a caller rendering these to its own vocabulary wants.
/// `#[non_exhaustive]` would replace that compile error with a wildcard arm, and
/// a wildcard arm over a *classification* has nothing honest to return — the
/// Python binding's had to invent the word `"unknown"`, which is a vocabulary
/// term naming no leg of any derivation, handed to a caller at the one surface
/// that exists to let it check the depth for itself.
///
/// The argument for openness is weaker here than anywhere else in this crate,
/// because these variants are not a list of things that happen to exist. They
/// are the legs of one fixed arithmetic, plus its floor and its ceiling, and
/// `depth_from` takes nothing but a [`DepthInputs`] — so a new cause can only
/// arrive with a new field there, which is a breaking change to a serialized
/// plan already.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DepthCause {
    /// The registry's declared row bound was the narrowest input.
    Declaration,
    /// The provider's reported cardinality was narrower than the declaration.
    Cardinality,
    /// The applied selectivity scaled the bound below what the declaration and
    /// cardinality allowed.
    Selectivity,
    /// The request's licensed row prefix was the narrowest input.
    LicensedPrefix,
    /// Every other input reached zero and the floor lifted the read to a single
    /// probing row, so that emptiness is reported by the producer rather than
    /// claimed by the plan.
    ///
    /// Zero arrives by every road the derivation has — a declaration, a
    /// measurement, a selectivity that scaled the bound to nothing, or a request
    /// licensing no rows — and the last of those is reported here even under an
    /// unbounded declaration, where it is the only input the derivation had.
    /// The alternative would credit the request's bound with a depth of one that
    /// the request asked zero of.
    Floor,
    /// The declaration promised more rows than a read can reach and no licensed
    /// prefix narrowed it, so the depth is the deepest a read can be taken to.
    ///
    /// A prefix that is itself [`u64::MAX`] narrows nothing, so it lands here
    /// rather than under [`Self::LicensedPrefix`]: the recorded depth would be
    /// the same number with the prefix absent, and naming it as the cause would
    /// credit the request's bound with a narrowing the request did not make.
    Unbounded,
    /// The derived bound was finite but deeper than a plan can record, so it sits
    /// at the read ceiling.
    ///
    /// Decided by the clamp itself rather than by a comparison beside it, so the
    /// depth and this cause cannot disagree about where the ceiling is — the
    /// full argument is on
    /// [`depth_cause`](crate::depth_cause). It reaches this variant from either
    /// branch of the derivation: a finite declaration whose narrowed bound is
    /// deeper than the ceiling, and an unbounded one whose licensed prefix is.
    ReadCeiling,
}

/// One entry of a statistics snapshot: what a provider said about one subject
/// planning consulted.
///
/// A subject is here for one of two reasons, and the row reads the same either
/// way. A **stratum** is here because a depth was derived for it; its row is a
/// projection of the [`DepthInputs`] recorded in
/// [`Plan::stratum_derivations`](Plan::stratum_derivations), so the two records
/// state the same statistics and [`Plan::certify`] refuses a plan in which they
/// disagree. A **request predicate** is here because planning asked about it in
/// order to report: nothing derives a number from it — only a stratum's own
/// selectivity bounds a stratum's depth — so its row is context alone.
///
/// A subject that is both carries the stratum's row, because that is the
/// consultation that bound a depth.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatisticsEntry {
    /// The subject this row reports on: a stratum a depth was derived for, or
    /// the predicate of one of the request's terms.
    ///
    /// Those two are the whole vocabulary, because they are the only subjects
    /// planning consults — [`Plan::certify`] refuses a row naming anything else,
    /// as [`PlanError::UnconsultedStatisticsSubject`].
    pub subject: String,
    /// The cardinality the statistics provider reported for it, or `None` when
    /// it reported none.
    ///
    /// Absent rather than zero, for the reason
    /// [`DepthInputs::cardinality`] is: "the provider measured nothing" and "the
    /// provider measured zero" are different facts, and collapsing them would
    /// turn silence into a claim that no row matches.
    pub cardinality: Option<u64>,
    /// An optional selectivity in parts per million.
    pub selectivity_ppm: Option<u64>,
    /// The strictly ascending request-term indices whose reported selectivity
    /// contributed to [`Self::selectivity_ppm`], for the reason
    /// [`DepthInputs::selectivity_terms`] records them — and held to the same two
    /// refusals, in the same two places: the order and the distinctness at the
    /// decoder, the addressability at [`Plan::certify`].
    pub selectivity_terms: Vec<u32>,
}

/// The entries of a [`StatisticsSnapshot`]: ascending by subject, each subject
/// named once.
///
/// # The order is the type's law, not the encoder's
///
/// A plan's identity is a digest of its canonical bytes, and [`Plan`] documents
/// that two plans are equal iff their canonical bytes are equal iff their ids
/// are. A bare `Vec` cannot hold that up: comparing two snapshots compares their
/// vectors position by position, so a snapshot built descending is *unequal* to
/// its ascending twin — while an encoder that sorted before writing would give
/// the two identical bytes and therefore one identity. That is the biconditional
/// broken in the middle, and it is broken for exactly as long as the ordering
/// law lives in the encoder rather than in the value.
///
/// So the law lives here, where [`Plan::stratum_derivations`] already keeps its
/// own: order is established on construction, every read is of an ordered
/// sequence, and the encoder writes what it is given. Two constructions from the
/// same entries in any order are the same value, byte for byte and field for
/// field.
///
/// # Order is established; a duplicate is refused
///
/// The two are treated differently because they carry different amounts of
/// information. The order a caller happened to build its entries in says nothing
/// about the data — the snapshot is a set of rows keyed by subject, so
/// establishing the ascending order loses nothing a reader could have wanted.
///
/// A repeated subject is not like that. Two rows for one subject are two answers
/// to one question, and nothing in the value says which the plan was planned
/// against: keeping the first, the last, or the wider of them would be inventing
/// a rule the data does not carry. It is refused by name with
/// [`PlanError::DuplicateStatisticsSubject`], on every path in — including
/// [`StatisticsEntries::from_json`], so a hand-written JSON document is held to the same law as a caller
/// with a `Vec`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StatisticsEntries(Vec<StatisticsEntry>);

impl StatisticsEntries {
    /// The entries of `entries`, ordered ascending by subject.
    ///
    /// # Errors
    ///
    /// [`PlanError::DuplicateStatisticsSubject`] when two entries name one
    /// subject.
    pub fn new(mut entries: Vec<StatisticsEntry>) -> Result<Self, PlanError> {
        entries.sort_unstable_by(|left, right| left.subject.cmp(&right.subject));
        if let Some(pair) = entries
            .windows(2)
            .find(|pair| pair[0].subject == pair[1].subject)
        {
            return Err(PlanError::DuplicateStatisticsSubject {
                subject: pair[0].subject.clone(),
            });
        }
        Ok(Self(entries))
    }

    /// The row this snapshot records for `subject`, or `None` when it records
    /// none.
    ///
    /// A binary search rather than a scan, which the ascending order makes
    /// exact. [`Plan::certify`] asks this once per stratum, so a scan would make
    /// certifying a plan quadratic in a plan's own size — over a value that
    /// arrives from wherever a plan arrives from.
    #[must_use]
    pub fn get_subject(&self, subject: &str) -> Option<&StatisticsEntry> {
        self.0
            .binary_search_by(|entry| entry.subject.as_str().cmp(subject))
            .ok()
            .map(|index| &self.0[index])
    }
}

impl core::ops::Deref for StatisticsEntries {
    type Target = [StatisticsEntry];

    /// Read-only slice access: iteration, indexing, `len`, `to_vec`.
    ///
    /// Read-only is the point. A `&mut` view would let a caller move one
    /// subject's text and leave the sequence unordered or doubled, which is the
    /// state this type exists to make unrepresentable; an edit goes through
    /// [`Self::new`], which re-establishes the law over the whole sequence.
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<'a> IntoIterator for &'a StatisticsEntries {
    type Item = &'a StatisticsEntry;
    type IntoIter = core::slice::Iter<'a, StatisticsEntry>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

impl TryFrom<Vec<StatisticsEntry>> for StatisticsEntries {
    type Error = PlanError;

    /// [`StatisticsEntries::new`], the law every path in is held to.
    fn try_from(entries: Vec<StatisticsEntry>) -> Result<Self, Self::Error> {
        Self::new(entries)
    }
}

/// The statistics a plan was planned against, for every subject planning
/// consulted.
///
/// Statistics are an explicit input to planning, not something the planner
/// reaches into a store for; the emitted plan records what it assumed so a
/// replay against moved statistics is a detectable condition rather than a
/// silent replan. "What it assumed" is defined rather than implied: an entry
/// exists for every subject planning consulted, and each statistic is absent
/// when the provider reported none — so a subject the provider was silent about
/// is still named, and a subject nothing consulted is absent rather than
/// recorded as empty.
///
/// The strata are here too, and so are their statistics in
/// [`Plan::stratum_derivations`], because the two answer different questions. A
/// derivation binds a stratum's statistics to the one depth they produced, which
/// is what makes that depth recomputable. This names, in one place, every subject
/// an answer to this plan depended on a provider for, whether or not a number
/// came of it — which is what makes "the statistics moved" a question a caller
/// can ask of the snapshot alone. A stratum's entry here is a projection of its
/// derivation rather than a second consultation, and [`Plan::certify`] refuses a
/// plan whose two records of one stratum disagree.
///
/// # Both halves of that claim are checked
///
/// "An entry for every subject consulted, and none for a subject nothing
/// consulted" is two statements, and a checker that enforced only the first
/// would leave the second wherever a forger reached for it — a row can be added
/// as easily as removed, and the plan then reads back as evidence about a
/// consultation that never happened. [`Plan::certify`] refuses both directions:
/// [`PlanError::DerivationWithoutStatisticsEntry`] for a stratum named nowhere
/// here, and [`PlanError::UnconsultedStatisticsSubject`] for a row naming
/// neither a stratum nor a request predicate.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StatisticsSnapshot {
    /// A caller-supplied label for the statistics provider.
    pub source: String,
    /// The provider-declared revision of the snapshot.
    pub revision: String,
    /// The snapshot's entries, ascending by subject.
    ///
    /// A [`StatisticsEntries`] rather than a `Vec`, so that order is a property
    /// of the value and not of the encoder that writes it: the bytes — and
    /// therefore the plan's identity — are a pure function of the entries, and
    /// so is equality, which is what makes [`Plan`]'s biconditional true rather
    /// than nearly true. A snapshot naming one subject twice is refused at
    /// construction rather than ordered into an arbitrary winner, because two
    /// rows for one subject are two answers to one question.
    pub entries: StatisticsEntries,
}

/// A retrieval plan: pure data, versioned and content-addressed.
///
/// Every field is public and owned, so a caller can inspect and edit the plan
/// and hand it back. [`Plan::id`] is the plan's canonical identity; two plans
/// are equal iff their content fields are equal iff their canonical bytes and
/// ids are equal.
///
/// [`Plan::origin`] is the one field outside that biconditional, because it is
/// provenance rather than content: a plan and its own decoded round trip are the
/// same plan and must keep one identity, yet they are reached differently and
/// are therefore admitted against different registry identities. It is absent
/// from [`Plan::canonical_bytes`] and from equality for that single reason.
#[derive(Clone, Debug)]
pub struct Plan {
    /// The plan layout version. Callers constructing a plan by hand must set
    /// this to [`PLAN_VERSION`](crate::PLAN_VERSION); a decoded plan whose header
    /// disagrees in the other direction is refused by
    /// [`Plan::from_canonical_bytes`].
    pub version: u16,
    /// The request terms this plan was built for, in caller order.
    pub request_terms: Vec<RequestTerm>,
    /// Original hard membership conditions applied inside every stratum before
    /// depth. Their order and complete values are identity-bearing; they never
    /// become ranked request terms or fusion weights.
    pub constraints: Vec<RequestTerm>,
    /// How much of the answer the request asked for, and therefore the bound
    /// [`Self::stratum_depths`] was derived under.
    ///
    /// It is content rather than provenance, and therefore part of [`Self::id`],
    /// because a plan for five rows and a plan for five hundred are different
    /// plans: under a request whose strata declare disjoint candidate blocks
    /// they record different depths, emit different `LIMIT`s and read different
    /// numbers of rows. Two plans that agree on everything else and disagree
    /// here must not share an identity, or a caller comparing identities would
    /// be told two different reads were the same one.
    ///
    /// It is also what lets a bound mismatch be caught rather than guessed at.
    /// The depths below are honest for *this* bound; fusing the compiled bundle
    /// at another is refused by name
    /// ([`FusionError::ReadBoundMismatch`](crate::FusionError::ReadBoundMismatch)),
    /// because a depth derived for five rows cannot serve five hundred and the
    /// recorded depth would be describing a read nobody asked for.
    pub read_bound: ReadBound,
    /// The producers selected, with the request terms each was bound to.
    pub producer_bindings: Vec<ProducerBinding>,
    /// Every producer considered, selected or rejected, with reasons.
    pub producer_decisions: Vec<ProducerDecision>,
    /// Every request term that reached no producer, ascending by index.
    ///
    /// The planner records one entry per term no binding carries, with the
    /// reason that term went unserved. It is not derivable from
    /// [`Self::producer_bindings`] alone: "nothing accepts this shape" and
    /// "something accepts it but every acceptor was rejected" are different
    /// facts about a registry, and only the planner saw both.
    ///
    /// # What an empty list means
    ///
    /// That every request term reached a producer **with its content**: some
    /// binding carries the term, and the alternative that matched it renders at
    /// least one of its facets into an argument position, so the emitted query
    /// text contains it. A producer that matches a term and declares no
    /// placement for it is not serving that term — it is being called with the
    /// term absent from its arguments — and the term appears here as
    /// [`UnservedReason::AcceptedWithoutPlacement`] rather than in that
    /// producer's [`ProducerBinding::request_terms`].
    ///
    /// Read the evidence through [`Self::unserved_evidence`] rather than from
    /// this field: an edited plan's bindings and this list can disagree, and the
    /// accessor reports what the plan in hand actually supports.
    pub unserved_terms: Vec<UnservedTerm>,
    /// Per-stratum maximum depth, keyed by stratum label.
    ///
    /// Written to JSON in ascending stratum order, never in the map's hash
    /// order.
    pub stratum_depths: FastMap<Iri, u32>,
    /// What each of those depths was derived from, keyed by the same labels.
    ///
    /// One entry per stratum in [`Self::stratum_depths`], carrying every input
    /// [`depth_from`](crate::depth_from) consumed to produce it. This is what
    /// makes a recorded depth a checkable claim rather than an asserted one:
    /// [`Self::certify`] recomputes each depth from the inputs beside it and
    /// refuses a plan the two disagree about.
    ///
    /// A [`BTreeMap`](std::collections::BTreeMap) rather than a
    /// [`HashMap`](std::collections::HashMap) so the ordering law lives in the
    /// type instead of in a sort the encoder has to remember — the depths above
    /// predate that reasoning and are sorted at the encoder instead.
    pub stratum_derivations: BTreeMap<Iri, DepthInputs>,
    /// The statistics snapshot the plan was planned against.
    pub statistics_snapshot: StatisticsSnapshot,
    /// The live registry instance the plan was planned against. This is a
    /// process-lifetime value, so it is compared only when
    /// [`Plan::origin`] says the plan never left the process that recorded it;
    /// a [`PlanOrigin::Deserialized`] plan is admitted against
    /// [`Plan::registry_content_fingerprint`] instead.
    pub registry_instance_id: RegistryId,
    /// The durable, instance-independent fingerprint of the registry's declared
    /// contents the plan was planned against.
    pub registry_content_fingerprint: String,
    /// Where this plan value came from, which decides which registry identity
    /// admission holds it to.
    ///
    /// Absent from the JSON form and from [`Plan::canonical_bytes`]: it describes
    /// how this value was *reached*, not what it says, so encoding it would give
    /// a plan and its own round trip two identities. Every decode path
    /// therefore yields [`PlanOrigin::Deserialized`], which is
    /// [`PlanOrigin`]'s [`Default`].
    pub origin: PlanOrigin,
}

/// Native matching/placement output shared by the two depth policies.
#[derive(Clone, Debug)]
pub(crate) struct PlanParts {
    pub(crate) request_terms: Vec<RequestTerm>,
    pub(crate) producer_bindings: Vec<ProducerBinding>,
    pub(crate) producer_decisions: Vec<ProducerDecision>,
    pub(crate) unserved_terms: Vec<UnservedTerm>,
    pub(crate) stratum_depths: FastMap<Iri, u32>,
    pub(crate) stratum_derivations: BTreeMap<Iri, DepthInputs>,
    pub(crate) declared_rows: BTreeMap<Iri, u64>,
    pub(crate) statistics_snapshot: StatisticsSnapshot,
    pub(crate) registry_instance_id: RegistryId,
    pub(crate) registry_content_fingerprint: String,
    pub(crate) origin: PlanOrigin,
}

impl PartialEq for Plan {
    /// Equality over the plan's content, which excludes [`Plan::origin`].
    ///
    /// The type documents that two plans are equal iff their canonical bytes
    /// are equal iff their ids are equal, and origin is deliberately not in the
    /// canonical bytes; comparing it here would break that biconditional and
    /// make a plan unequal to its own decoded round trip.
    fn eq(&self, other: &Self) -> bool {
        self.version == other.version
            && self.request_terms == other.request_terms
            && self.constraints == other.constraints
            && self.read_bound == other.read_bound
            && self.producer_bindings == other.producer_bindings
            && self.producer_decisions == other.producer_decisions
            && self.unserved_terms == other.unserved_terms
            && self.stratum_depths == other.stratum_depths
            && self.stratum_derivations == other.stratum_derivations
            && self.statistics_snapshot == other.statistics_snapshot
            && self.registry_instance_id == other.registry_instance_id
            && self.registry_content_fingerprint == other.registry_content_fingerprint
    }
}

impl Eq for Plan {}

impl Plan {
    /// The version this build writes and understands.
    pub const VERSION: u16 = PLAN_VERSION;

    /// The plan's canonical, length-framed bytes.
    ///
    /// The encoding is a pure function of the plan's fields. Map entries are
    /// sorted by key, so it does not depend on `HashMap` iteration order, and
    /// all integers are little-endian, so it is identical on every target.
    #[must_use]
    pub fn canonical_bytes(&self) -> Vec<u8> {
        let mut writer = Writer::new();
        writer.u16(self.version);
        write_request_terms(&mut writer, &self.request_terms);
        write_bindings(&mut writer, &self.producer_bindings);
        write_decisions(&mut writer, &self.producer_decisions);
        write_depths(&mut writer, &self.stratum_depths);
        write_derivations(&mut writer, &self.stratum_derivations);
        write_statistics(&mut writer, &self.statistics_snapshot);
        writer.u64(self.registry_instance_id.as_u64());
        writer.string(&self.registry_content_fingerprint);
        write_unserved_terms(&mut writer, &self.unserved_terms);
        write_read_bound(&mut writer, self.read_bound);
        // A tagged tail extends the layout without moving or reinterpreting
        // any existing byte. Ordinary plans keep their original bytes and id;
        // older readers refuse this scoped extension as trailing content.
        if !self.constraints.is_empty() {
            writer.u8(0x53);
            write_request_terms(&mut writer, &self.constraints);
        }
        writer.into_bytes()
    }

    /// Decode a plan from its canonical bytes.
    ///
    /// # Errors
    ///
    /// [`PlanError`] when the encoding is truncated, carries an unknown tag or
    /// invalid UTF-8, contains an invalid IRI, has trailing bytes, or — loudly,
    /// as its own variant — begins with a version this build does not write.
    pub fn from_canonical_bytes(bytes: &[u8]) -> Result<Self, PlanError> {
        let mut reader = Reader::new(bytes);
        let version = reader.u16()?;
        if version != PLAN_VERSION {
            return Err(PlanError::VersionMismatch {
                found: version,
                expected: PLAN_VERSION,
            });
        }
        let request_terms = read_request_terms(&mut reader)?;
        let producer_bindings = read_bindings(&mut reader)?;
        let producer_decisions = read_decisions(&mut reader)?;
        let stratum_depths = read_depths(&mut reader)?;
        let stratum_derivations = read_derivations(&mut reader)?;
        let statistics_snapshot = read_statistics(&mut reader)?;
        let registry_instance_id = RegistryId::from_raw(reader.u64()?);
        let registry_content_fingerprint = reader.string("registry content fingerprint")?;
        let unserved_terms = read_unserved_terms(&mut reader)?;
        let read_bound = read_read_bound(&mut reader)?;
        let constraints = if reader.remaining() == 0 {
            Vec::new()
        } else {
            let extra = reader.remaining();
            if reader.u8()? != 0x53 {
                return Err(PlanError::TrailingBytes { extra });
            }
            let constraints = read_request_terms(&mut reader)?;
            if constraints.is_empty() {
                return Err(PlanError::InvalidJson {
                    pointer: String::new(),
                    reason: "a scoped plan extension must carry a constraint".to_owned(),
                });
            }
            constraints
        };
        reader.finish()?;
        // Reconstructed from bytes, so the instance id just read is a counter
        // value this process cannot have minted; the plan is held to its
        // content fingerprint instead. Recorded here rather than inferred at
        // admission, which cannot tell a foreign counter from a stale one.
        let plan = Self {
            origin: PlanOrigin::Deserialized,
            version,
            request_terms,
            constraints,
            read_bound,
            producer_bindings,
            producer_decisions,
            unserved_terms,
            stratum_depths,
            stratum_derivations,
            statistics_snapshot,
            registry_instance_id,
            registry_content_fingerprint,
        };
        plan.validate_order_bound()?;
        Ok(plan)
    }

    /// The plan's content identity.
    #[must_use]
    pub fn id(&self) -> PlanId {
        PlanId::from_canonical(&self.canonical_bytes())
    }

    /// Recompute every recorded depth from its own recorded inputs, and refuse a
    /// plan the two disagree about.
    ///
    /// A plan is untrusted input: it can be edited, and it can be forged. Its
    /// depths are the numbers that decide how deep each stratum is actually read,
    /// so a depth nothing checks is a number a caller must take on the plan's
    /// word. Because [`Self::stratum_derivations`] records every input
    /// [`depth_from`](crate::depth_from) consumes, that word is checkable: this
    /// runs the planner's own arithmetic over the plan's own evidence and
    /// compares.
    ///
    /// # This is the cold path
    ///
    /// Admission does **not** call this, deliberately. Admitting a plan is on the
    /// hot path of every read, and it answers a different question — is this plan
    /// still valid against the registry and statistics in force *now*. Certifying
    /// asks whether the plan is internally coherent *at all*, which is a property
    /// of the value alone and does not change between admissions. Splitting them
    /// keeps the per-read cost where it was and leaves the check available to
    /// anyone receiving a plan from somewhere they do not control.
    ///
    /// # The two records of one stratum must agree
    ///
    /// A stratum's statistics are recorded twice — in [`Self::stratum_derivations`],
    /// bound to the depth they produced, and in [`Self::statistics_snapshot`],
    /// which names every subject planning consulted. The planner writes the
    /// second as a projection of the first, so they agree by construction in any
    /// plan it emitted; a plan in which they differ was edited or forged, and its
    /// two readings license different depths with nothing saying which is the
    /// measurement. Both directions are checked here, so neither record can
    /// quietly become the other's contradiction.
    ///
    /// The snapshot's own membership is checked in both directions too: a
    /// stratum it does not name is refused, and so is a row naming a subject
    /// planning never consulted — which is anything that is neither a stratum
    /// nor the predicate of one of this plan's request terms. The first
    /// direction alone would let a forged plan *add* evidence, which reads back
    /// as a consultation that did not happen.
    ///
    /// # Which stratum a refusal names is a function of the plan
    ///
    /// Every loop below walks a sorted key list or a
    /// [`BTreeMap`](std::collections::BTreeMap), never [`Self::stratum_depths`]
    /// in its own iteration order. A `HashMap` walk would make the *first*
    /// disagreement a plan carries several of depend on hash order, so two
    /// processes refusing one forged plan could name two different strata and a
    /// caller comparing the messages would think the plans differed.
    ///
    /// # Errors
    ///
    /// [`PlanError::DepthNotDerivable`] when a recorded depth is not the depth
    /// its inputs derive; [`PlanError::DepthWithoutDerivation`] and
    /// [`PlanError::DerivationWithoutDepth`] when the depth and derivation maps
    /// do not name the same strata;
    /// [`PlanError::DerivationWithoutStatisticsEntry`] when the snapshot does not
    /// name a stratum a depth was derived for;
    /// [`PlanError::StatisticsEntryContradictsDerivation`] when it names one and
    /// says something else about it; and
    /// [`PlanError::SelectivityTermOutOfRange`] when a derivation's or a snapshot
    /// row's recorded selectivity-term run addresses a term this plan's own
    /// request does not carry; and
    /// [`PlanError::UnconsultedStatisticsSubject`] when the snapshot names a
    /// subject that is neither a stratum nor a predicate of one of this plan's
    /// request terms. Each is a refusal rather than a repair: a plan whose depth
    /// and evidence disagree has no reading under which one of them is the truth.
    pub fn certify(&self) -> Result<(), PlanError> {
        self.validate_order_bound()?;
        for constraint in &self.constraints {
            crate::planner::validate_term(constraint)?;
        }
        let mut recorded: Vec<(&Iri, u32)> = self
            .stratum_depths
            .iter()
            .map(|(stratum, depth)| (stratum, *depth))
            .collect();
        recorded.sort_unstable_by(|left, right| left.0.cmp(right.0));
        for (stratum, depth) in recorded {
            let Some(inputs) = self.stratum_derivations.get(stratum) else {
                return Err(PlanError::DepthWithoutDerivation {
                    stratum: stratum.as_str().to_owned(),
                });
            };
            let derived = crate::depth_from(inputs);
            if derived != depth {
                return Err(PlanError::DepthNotDerivable {
                    stratum: stratum.as_str().to_owned(),
                    recorded: depth,
                    derived,
                });
            }
        }
        for (stratum, inputs) in &self.stratum_derivations {
            if !self.stratum_depths.contains_key(stratum) {
                return Err(PlanError::DerivationWithoutDepth {
                    stratum: stratum.as_str().to_owned(),
                });
            }
            // The run's own addressability before the two records are compared,
            // so a plan that is wrong in both ways is named by the narrower fact:
            // a contradiction between two runs is a question about which of them
            // is the measurement, and it is not worth asking of a run that
            // addresses nothing.
            require_addressable(
                stratum.as_str(),
                &inputs.selectivity_terms,
                self.request_terms.len(),
            )?;
            reconcile(stratum, inputs, &self.statistics_snapshot)?;
        }
        // The subjects planning consults, which is exactly the set a snapshot row
        // may name: every stratum a depth was derived for, and the predicate of
        // every request term. Both are read off this plan, which is what makes
        // the question a property of the value.
        //
        // Materialized once rather than searched per row. The loop below is over
        // the snapshot, and asking `stratum_derivations` and `request_terms`
        // afresh for each of its rows would make certifying a plan quadratic in
        // that plan's own size — over a value that arrives from wherever a plan
        // arrives from.
        let mut consulted: BTreeSet<&str> =
            self.stratum_derivations.keys().map(Iri::as_str).collect();
        consulted.extend(
            self.request_terms
                .iter()
                .filter_map(crate::planner::term_predicate)
                .map(Iri::as_str),
        );
        for entry in &self.statistics_snapshot.entries {
            require_addressable(
                &entry.subject,
                &entry.selectivity_terms,
                self.request_terms.len(),
            )?;
            if !consulted.contains(entry.subject.as_str()) {
                return Err(PlanError::UnconsultedStatisticsSubject {
                    subject: entry.subject.clone(),
                });
            }
        }
        Ok(())
    }

    /// Enforce the read-order license at every untrusted plan ingress.
    pub(crate) fn validate_order_bound(&self) -> Result<(), PlanError> {
        if matches!(self.read_bound, ReadBound::Bounded(_)) {
            return Ok(());
        }
        for (stratum, inputs) in &self.stratum_derivations {
            if inputs.licensed_prefix.is_some() {
                return Err(PlanError::OrderBoundPrefix {
                    stratum: stratum.as_str().to_owned(),
                });
            }
        }
        if !matches!(self.read_bound, ReadBound::CallerOrdered(_)) {
            return Ok(());
        }
        let mut depths: Vec<_> = self.stratum_depths.iter().collect();
        depths.sort_unstable_by(|left, right| left.0.cmp(right.0));
        for (stratum, &depth) in depths {
            let inputs = self.stratum_derivations.get(stratum).ok_or_else(|| {
                PlanError::DepthWithoutDerivation {
                    stratum: stratum.as_str().to_owned(),
                }
            })?;
            let derived = crate::depth_from(inputs);
            if derived != depth {
                return Err(PlanError::DepthNotDerivable {
                    stratum: stratum.as_str().to_owned(),
                    recorded: depth,
                    derived,
                });
            }
        }
        Ok(())
    }

    /// Which recorded input bound `stratum`'s depth, or `None` when the plan
    /// records no derivation for it.
    ///
    /// A depth of one is the motivating case. It arrives by four different roads
    /// — a declaration of zero or one row, a measured cardinality, a selectivity
    /// that scaled the bound down to nothing, or the floor that stops any of them
    /// reaching zero — and a caller looking at the number alone cannot tell which,
    /// even though the four have completely different remedies. Recording the
    /// inputs makes the question a total function of the plan.
    #[must_use]
    pub fn explain_depth(&self, stratum: &Iri) -> Option<DepthCause> {
        self.stratum_derivations
            .get(stratum)
            .map(crate::depth_cause)
    }

    /// The per-term evidence **this** plan supports: every request term no
    /// binding of it carries, ascending by index, each with the reason the plan
    /// records for it — or [`UnservedReason::Unbound`] when it records none.
    ///
    /// This is the value to report, and [`Self::unserved_terms`] is only one of
    /// its two inputs. A plan is editable, so its recorded list and its bindings
    /// can disagree in both directions, and each disagreement has an honest
    /// reading:
    ///
    /// * a term the recorded list names that a binding does serve is **not**
    ///   reported, because the plan in hand does serve it — reporting it would
    ///   raise an alarm the plan itself falsifies;
    /// * a term no binding serves that the recorded list omits **is** reported,
    ///   as [`UnservedReason::Unbound`], because narrowing a producer is a
    ///   legitimate edit and the term it stranded is exactly the quiet omission
    ///   this evidence exists to prevent.
    ///
    /// So the answer's evidence is always true of the plan that actually ran,
    /// and no forged or stale entry can make it claim otherwise.
    #[must_use]
    pub fn unserved_evidence(&self) -> Vec<UnservedTerm> {
        unserved_evidence(
            self.request_terms.len(),
            &self.producer_bindings,
            &self.unserved_terms,
        )
    }

    /// Derive the same loss under the original execution authority.
    ///
    /// # Errors
    /// Preserves scratch/output allocation and admission refusal.
    pub fn unserved_evidence_admitted(
        &self,
        workspace: &purrdf_sparql_eval::WorkspaceCapability,
    ) -> Result<purrdf_sparql_eval::AdmittedVec<UnservedTerm>, purrdf_sparql_eval::EvalError> {
        unserved_evidence_admitted(
            self.request_terms.len(),
            &self.producer_bindings,
            &self.unserved_terms,
            workspace,
        )
    }
}

/// Derive the same per-term loss for either planning policy.
pub(crate) fn unserved_evidence(
    request_terms: usize,
    bindings: &[ProducerBinding],
    unserved_terms: &[UnservedTerm],
) -> Vec<UnservedTerm> {
    unserved_evidence_admitted(
        request_terms,
        bindings,
        unserved_terms,
        &purrdf_sparql_eval::WorkspaceCapability::resident(),
    )
    .expect("resident evidence allocation")
    .try_into_resident()
    .expect("resident derivation has no native grant")
}

pub(crate) fn unserved_evidence_admitted(
    request_terms: usize,
    bindings: &[ProducerBinding],
    unserved_terms: &[UnservedTerm],
    workspace: &purrdf_sparql_eval::WorkspaceCapability,
) -> Result<purrdf_sparql_eval::AdmittedVec<UnservedTerm>, purrdf_sparql_eval::EvalError> {
    let mut served = purrdf_sparql_eval::AdmittedVec::from_iter_admitted(
        (0..request_terms).map(|_| false),
        workspace,
    )?;
    for binding in bindings {
        for index in &binding.request_terms {
            if let Some(slot) = served.get_mut(*index as usize) {
                *slot = true;
            }
        }
    }
    purrdf_sparql_eval::AdmittedVec::from_iter_admitted(
        served
            .iter()
            .enumerate()
            .filter(|(_, served)| !**served)
            .map(|(index, _)| {
                let request_term = u32::try_from(index).unwrap_or(u32::MAX);
                UnservedTerm {
                    request_term,
                    reason: unserved_terms
                        .iter()
                        .find(|entry| entry.request_term == request_term)
                        .map_or(UnservedReason::Unbound, |entry| entry.reason),
                }
            }),
        workspace,
    )
}

/// The canonical discriminator byte a vector term's metric is written as.
///
/// The byte lands in a plan's identity, so the mapping is fixed forever: a tag
/// once issued keeps its meaning in every build that reads it, and a new metric
/// takes a new byte rather than renumbering the existing ones.
fn metric_tag(metric: Metric) -> u8 {
    match metric {
        Metric::Cosine => METRIC_COSINE,
        Metric::Dot => METRIC_DOT,
        Metric::Euclidean => METRIC_EUCLIDEAN,
    }
}

/// The metric a canonical discriminator byte names.
///
/// An unrecognised byte is a typed refusal, never a nearest-known metric. A
/// plan written by a build that knows a metric this one does not is asking a
/// question this build cannot answer, and answering it under a substituted
/// metric would return a confidently wrong result for a plan whose identity the
/// caller still recognises.
fn metric_from_tag(tag: u8) -> Result<Metric, PlanError> {
    match tag {
        METRIC_COSINE => Ok(Metric::Cosine),
        METRIC_DOT => Ok(Metric::Dot),
        METRIC_EUCLIDEAN => Ok(Metric::Euclidean),
        tag => Err(PlanError::InvalidTag {
            what: "metric",
            tag,
        }),
    }
}

/// The canonical discriminator byte a producer's rejection reason is written as.
fn reason_tag(reason: RejectionReason) -> u8 {
    match reason {
        RejectionReason::NotRanked => REJECT_NOT_RANKED,
        RejectionReason::NoAcceptedTerm => REJECT_NO_ACCEPTED_TERM,
        RejectionReason::DepthExceeded => REJECT_DEPTH_EXCEEDED,
        RejectionReason::UnsatisfiedConstraint => REJECT_UNSATISFIED_CONSTRAINT,
    }
}

/// The rejection reason a canonical discriminator byte names.
///
/// Refused rather than defaulted, for the reason [`metric_from_tag`] is: the
/// reason a producer was dropped is the evidence a caller reads to find out why
/// its answer is narrower than it expected, and a substituted reason is worse
/// than no plan at all.
fn reason_from_tag(tag: u8) -> Result<RejectionReason, PlanError> {
    match tag {
        REJECT_NOT_RANKED => Ok(RejectionReason::NotRanked),
        REJECT_NO_ACCEPTED_TERM => Ok(RejectionReason::NoAcceptedTerm),
        REJECT_DEPTH_EXCEEDED => Ok(RejectionReason::DepthExceeded),
        REJECT_UNSATISFIED_CONSTRAINT => Ok(RejectionReason::UnsatisfiedConstraint),
        tag => Err(PlanError::InvalidTag {
            what: "rejection reason",
            tag,
        }),
    }
}

/// The canonical discriminator byte an unserved term's reason is written as.
fn unserved_tag(reason: UnservedReason) -> u8 {
    match reason {
        UnservedReason::NoProducerAccepts => UNSERVED_NO_PRODUCER_ACCEPTS,
        UnservedReason::EveryAcceptingProducerRejected => {
            UNSERVED_EVERY_ACCEPTING_PRODUCER_REJECTED
        }
        UnservedReason::AcceptedWithoutPlacement => UNSERVED_ACCEPTED_WITHOUT_PLACEMENT,
        UnservedReason::Unbound => UNSERVED_UNBOUND,
    }
}

/// The unserved-term reason a canonical discriminator byte names.
///
/// Refused rather than defaulted. The four reasons are distinguishable facts
/// about the registry — nothing accepted the term, something accepted it and
/// declared nowhere to put it, everything that accepted it was then rejected, or
/// the plan was edited — and collapsing one into another is exactly the loss
/// [`Plan::unserved_terms`] exists to prevent.
fn unserved_from_tag(tag: u8) -> Result<UnservedReason, PlanError> {
    match tag {
        UNSERVED_NO_PRODUCER_ACCEPTS => Ok(UnservedReason::NoProducerAccepts),
        UNSERVED_EVERY_ACCEPTING_PRODUCER_REJECTED => {
            Ok(UnservedReason::EveryAcceptingProducerRejected)
        }
        UNSERVED_ACCEPTED_WITHOUT_PLACEMENT => Ok(UnservedReason::AcceptedWithoutPlacement),
        UNSERVED_UNBOUND => Ok(UnservedReason::Unbound),
        tag => Err(PlanError::InvalidTag {
            what: "unserved term reason",
            tag,
        }),
    }
}

/// Write the per-term unserved evidence, length-framed and in list order.
///
/// The list order is the plan's own and is not re-sorted here: the planner
/// emits it ascending by request-term index, and the encoding reproduces the
/// field rather than imposing an order the value does not have.
pub(crate) fn write_unserved_terms(
    writer: &mut Writer<impl crate::canonical::CanonicalSink>,
    terms: &[UnservedTerm],
) {
    writer.u64(terms.len() as u64);
    for term in terms {
        writer.u32(term.request_term);
        writer.u8(unserved_tag(term.reason));
    }
}

/// Read the per-term unserved evidence.
///
/// The pre-allocation is capped rather than taken from the framed count: the
/// count is untrusted input, and reserving what a forged length asks for would
/// let a short, malformed plan demand an arbitrary allocation before a single
/// element is read. Every decoder in this module caps the same way.
pub(crate) fn read_unserved_terms(reader: &mut Reader<'_>) -> Result<Vec<UnservedTerm>, PlanError> {
    let count = reader.count()?;
    let mut terms = Vec::with_capacity(count.min(1024));
    for _ in 0..count {
        let request_term = reader.u32()?;
        let reason = unserved_from_tag(reader.u8()?)?;
        terms.push(UnservedTerm {
            request_term,
            reason,
        });
    }
    Ok(terms)
}

/// Write the request's read bound: its arm's discriminator byte, then the row
/// count the bounded arm carries.
///
/// The count goes out as a `u64` rather than as the `usize` [`TopK`] holds, so
/// the bytes — and therefore the identity digested from them — are the same on a
/// 32-bit and a 64-bit target. A count wider than a `u64` is not expressible in a `usize`
/// on any target this workspace builds for, so the conversion cannot lose one.
fn write_read_bound(writer: &mut Writer, bound: ReadBound) {
    match bound {
        ReadBound::Complete => writer.u8(BOUND_COMPLETE),
        ReadBound::Bounded(top_k) => {
            writer.u8(BOUND_BOUNDED);
            writer.u64(top_k.get() as u64);
        }
        ReadBound::CallerOrdered(top_k) => {
            writer.u8(BOUND_CALLER_ORDERED);
            writer.u64(top_k.get() as u64);
        }
    }
}

/// Read the read bound written by [`write_read_bound`].
///
/// An unknown arm byte is a refusal for the reason every other tag in this module
/// is refused: the two arms license different depths, so reading one as the other
/// would admit a plan whose recorded depths were derived under a bound this build
/// then ignored.
///
/// A count a `usize` cannot hold is refused rather than clamped. Clamping it
/// would answer a narrower question than the plan asked while still reporting the
/// plan's own identity, and a bound is the one field where "smaller" is not a
/// safe direction — it is the number the recorded depths were derived from.
fn read_read_bound(reader: &mut Reader<'_>) -> Result<ReadBound, PlanError> {
    match reader.u8()? {
        BOUND_COMPLETE => Ok(ReadBound::Complete),
        tag @ (BOUND_BOUNDED | BOUND_CALLER_ORDERED) => {
            let rows = reader.u64()?;
            let rows = usize::try_from(rows).map_err(|_| PlanError::InvalidTag {
                what: "read bound row count wider than this target's usize",
                tag,
            })?;
            Ok(if tag == BOUND_BOUNDED {
                ReadBound::Bounded(TopK::new(rows))
            } else {
                ReadBound::CallerOrdered(TopK::new(rows))
            })
        }
        tag => Err(PlanError::InvalidTag {
            what: "read bound",
            tag,
        }),
    }
}

/// Write an IRI as its length-framed canonical text.
fn write_iri(writer: &mut Writer<impl crate::canonical::CanonicalSink>, iri: &Iri) {
    writer.string(iri.as_str());
}

/// Read an IRI, re-parsing it with the kernel's own parser.
///
/// The text is validated on the way in rather than trusted because it came out
/// of a plan: a plan is untrusted input, and an [`Iri`] that skipped validation
/// would carry span offsets that do not describe its own bytes. `what` names
/// the field, so a refusal says which IRI was malformed.
pub(crate) fn read_iri(reader: &mut Reader<'_>, what: &'static str) -> Result<Iri, PlanError> {
    let text = reader.string(what)?;
    Iri::parse(&text)
}

/// Write an optional IRI as its canonical text through the writer's own
/// presence discriminant.
///
/// The counterpart of [`read_option_iri`], and the reason both exist: the
/// presence byte is the writer's, so an optional IRI is spelled exactly as
/// every other optional field is rather than by a constant that agrees with it
/// today.
fn write_option_iri(writer: &mut Writer, value: Option<&Iri>) {
    writer.option_string(value.map(Iri::as_str));
}

/// Read an optional IRI written by [`write_option_iri`], re-parsing a present
/// one for the reason [`read_iri`] re-parses.
///
/// An absence stays absent and a discriminant that is neither is refused by
/// [`Reader::option_string`] under the same `what` the IRI itself would be —
/// one field, one name, whichever half of it was malformed.
fn read_option_iri(reader: &mut Reader<'_>, what: &'static str) -> Result<Option<Iri>, PlanError> {
    reader
        .option_string(what)?
        .map(|text| Iri::parse(&text))
        .transpose()
}

/// Write an optional exact value as a presence byte and, when present, its raw
/// scaled integer.
///
/// The raw `i128` is written rather than a rendered decimal: it is the value's
/// exact representation, so the encoding neither rounds nor depends on a
/// formatter.
///
/// Written through [`Writer::option_i128`] rather than a presence byte of this
/// module's own, so the claim that the encoding spells "present" one way
/// throughout is a property of the code rather than of two constants that
/// happen to agree.
fn write_option_fixed(writer: &mut Writer, value: Option<Fixed>) {
    writer.option_i128(value.map(Fixed::into_raw));
}

/// Read an optional exact value written by [`write_option_fixed`].
///
/// A presence byte that is neither absent nor present is a refusal rather than
/// a treated-as-absent field, because silently reading a constrained endpoint
/// as unconstrained would widen the query the plan describes.
fn read_option_fixed(reader: &mut Reader<'_>) -> Result<Option<Fixed>, PlanError> {
    Ok(reader
        .option_i128("optional fixed value")?
        .map(Fixed::from_raw))
}

/// Write one request term: its arm's discriminator byte, then that arm's fields
/// in declaration order.
///
/// Every arm writes a fixed field sequence, so the encoding is a pure function
/// of the term. A vector term's components go out as exact bit patterns
/// ([`Writer::f32_bits`]), which is the same identity `RequestTerm`'s hand-written
/// `PartialEq` compares by — so two terms are equal exactly when their encodings
/// are, including the `0.0`/`-0.0` and `NaN` cases a float comparison would get
/// wrong in both directions.
fn write_request_term(writer: &mut Writer, term: &RequestTerm) {
    match term {
        RequestTerm::Lexical {
            text,
            language,
            predicate,
        } => {
            writer.u8(TERM_LEXICAL);
            writer.string(text);
            writer.option_string(language.as_deref());
            write_option_iri(writer, predicate.as_ref());
        }
        RequestTerm::Vector {
            embedding,
            metric,
            index_hint,
        } => {
            writer.u8(TERM_VECTOR);
            writer.u64(embedding.len() as u64);
            for value in embedding {
                writer.f32_bits(*value);
            }
            writer.u8(metric_tag(*metric));
            writer.option_string(index_hint.as_deref());
        }
        RequestTerm::Spatial {
            geometry,
            predicate,
            max_distance,
        } => {
            writer.u8(TERM_SPATIAL);
            writer.string(geometry);
            write_iri(writer, predicate);
            write_option_fixed(writer, *max_distance);
        }
        RequestTerm::Temporal {
            predicate,
            lower,
            upper,
        } => {
            writer.u8(TERM_TEMPORAL);
            write_iri(writer, predicate);
            writer.option_string(lower.as_deref());
            writer.option_string(upper.as_deref());
        }
        RequestTerm::NumericRange {
            predicate,
            lower,
            upper,
        } => {
            writer.u8(TERM_NUMERIC_RANGE);
            write_iri(writer, predicate);
            write_option_fixed(writer, *lower);
            write_option_fixed(writer, *upper);
        }
        RequestTerm::EntitySeed { entity } => {
            writer.u8(TERM_ENTITY_SEED);
            writer.string(entity.as_str());
        }
    }
}

/// Read one request term written by [`write_request_term`].
///
/// An unknown arm byte is a refusal: the request lattice is closed and grows by
/// addition, so a term this build cannot name is one a newer build wrote, and
/// planning it as some other arm would answer a different question.
fn read_request_term(reader: &mut Reader<'_>) -> Result<RequestTerm, PlanError> {
    match reader.u8()? {
        TERM_LEXICAL => {
            let text = reader.string("lexical text")?;
            let language = reader.option_string("lexical language")?;
            let predicate = read_option_iri(reader, "lexical predicate")?;
            Ok(RequestTerm::Lexical {
                text,
                language,
                predicate,
            })
        }
        TERM_VECTOR => {
            let count = reader.count()?;
            let mut embedding = Vec::with_capacity(count.min(1024));
            for _ in 0..count {
                embedding.push(reader.f32_bits()?);
            }
            let metric = metric_from_tag(reader.u8()?)?;
            let index_hint = reader.option_string("vector index hint")?;
            Ok(RequestTerm::Vector {
                embedding,
                metric,
                index_hint,
            })
        }
        TERM_SPATIAL => {
            let geometry = reader.string("spatial geometry")?;
            let predicate = read_iri(reader, "spatial predicate")?;
            let max_distance = read_option_fixed(reader)?;
            Ok(RequestTerm::Spatial {
                geometry,
                predicate,
                max_distance,
            })
        }
        TERM_TEMPORAL => {
            let predicate = read_iri(reader, "temporal predicate")?;
            let lower = reader.option_string("temporal lower endpoint")?;
            let upper = reader.option_string("temporal upper endpoint")?;
            Ok(RequestTerm::Temporal {
                predicate,
                lower,
                upper,
            })
        }
        TERM_NUMERIC_RANGE => {
            let predicate = read_iri(reader, "numeric range predicate")?;
            let lower = read_option_fixed(reader)?;
            let upper = read_option_fixed(reader)?;
            Ok(RequestTerm::NumericRange {
                predicate,
                lower,
                upper,
            })
        }
        TERM_ENTITY_SEED => Ok(RequestTerm::EntitySeed {
            entity: Term::new(reader.string("entity seed")?),
        }),
        tag => Err(PlanError::InvalidTag {
            what: "request term",
            tag,
        }),
    }
}

/// Write the request's terms, length-framed, in the caller's own order.
///
/// The order is identity-bearing — producer bindings index into it — so it is
/// never sorted.
pub(crate) fn write_request_terms(writer: &mut Writer, terms: &[RequestTerm]) {
    writer.u64(terms.len() as u64);
    for term in terms {
        write_request_term(writer, term);
    }
}

/// Read the request's terms, preserving the encoded order.
pub(crate) fn read_request_terms(reader: &mut Reader<'_>) -> Result<Vec<RequestTerm>, PlanError> {
    let count = reader.count()?;
    let mut terms = Vec::with_capacity(count.min(1024));
    for _ in 0..count {
        terms.push(read_request_term(reader)?);
    }
    Ok(terms)
}

/// Write the producer bindings: per binding, the producer IRI, its stratum, and
/// the request-term indices it receives.
///
/// The producer is written as a plain framed string rather than through
/// [`write_iri`] because a plan carries the registry's key byte-exactly — what
/// the host registered under, not a re-canonicalized spelling of it.
pub(crate) fn write_bindings(
    writer: &mut Writer<impl crate::canonical::CanonicalSink>,
    bindings: &[ProducerBinding],
) {
    writer.u64(bindings.len() as u64);
    for binding in bindings {
        writer.string(&binding.producer);
        write_iri(writer, &binding.stratum);
        writer.u64(binding.request_terms.len() as u64);
        for index in &binding.request_terms {
            writer.u32(*index);
        }
    }
}

/// Read the producer bindings written by [`write_bindings`].
///
/// The indices are read as-is. Whether they address the plan's own request is
/// not this decoder's question — it is a semantic claim, checked once at the
/// admission waist against the registry the plan will actually run on.
pub(crate) fn read_bindings(reader: &mut Reader<'_>) -> Result<Vec<ProducerBinding>, PlanError> {
    let count = reader.count()?;
    let mut bindings = Vec::with_capacity(count.min(1024));
    for _ in 0..count {
        let producer = reader.string("producer IRI")?;
        let stratum = read_iri(reader, "binding stratum")?;
        let term_count = reader.count()?;
        let mut request_terms = Vec::with_capacity(term_count.min(1024));
        for _ in 0..term_count {
            request_terms.push(reader.u32()?);
        }
        bindings.push(ProducerBinding {
            producer,
            stratum,
            request_terms,
        });
    }
    Ok(bindings)
}

/// Write every considered producer's decision, selected or rejected with its
/// reason.
///
/// Rejections are encoded beside selections rather than dropped: they are the
/// plan's account of why the answer is the shape it is, and an encoding that
/// kept only the selections would make two different plans hash alike.
pub(crate) fn write_decisions(
    writer: &mut Writer<impl crate::canonical::CanonicalSink>,
    decisions: &[ProducerDecision],
) {
    writer.u64(decisions.len() as u64);
    for decision in decisions {
        match decision {
            ProducerDecision::Selected { producer, stratum } => {
                writer.u8(DECISION_SELECTED);
                writer.string(producer);
                write_iri(writer, stratum);
            }
            ProducerDecision::Rejected { producer, reason } => {
                writer.u8(DECISION_REJECTED);
                writer.string(producer);
                writer.u8(reason_tag(*reason));
            }
        }
    }
}

/// Read the producer decisions written by [`write_decisions`].
pub(crate) fn read_decisions(reader: &mut Reader<'_>) -> Result<Vec<ProducerDecision>, PlanError> {
    let count = reader.count()?;
    let mut decisions = Vec::with_capacity(count.min(1024));
    for _ in 0..count {
        match reader.u8()? {
            DECISION_SELECTED => {
                let producer = reader.string("selected producer IRI")?;
                let stratum = read_iri(reader, "selected stratum")?;
                decisions.push(ProducerDecision::Selected { producer, stratum });
            }
            DECISION_REJECTED => {
                let producer = reader.string("rejected producer IRI")?;
                let reason = reason_from_tag(reader.u8()?)?;
                decisions.push(ProducerDecision::Rejected { producer, reason });
            }
            tag => {
                return Err(PlanError::InvalidTag {
                    what: "producer decision",
                    tag,
                });
            }
        }
    }
    Ok(decisions)
}

/// Write the per-stratum depths, sorted by stratum IRI.
///
/// This sort is where determinism is won. The field is a hash map, whose
/// iteration order is not a function of its contents alone (it follows the
/// insertion history and the build's table hasher), so encoding it in
/// iteration order would give one plan many identities. Sorting by the
/// stratum's canonical text makes the bytes — and therefore the plan id — a
/// pure function of the entries, on every target and in every process.
pub(crate) fn write_depths(writer: &mut Writer, depths: &FastMap<Iri, u32>) {
    let mut entries: Vec<(&Iri, u32)> = depths.iter().map(|(key, value)| (key, *value)).collect();
    entries.sort_by(|left, right| left.0.as_str().cmp(right.0.as_str()));
    writer.u64(entries.len() as u64);
    for (key, value) in entries {
        write_iri(writer, key);
        writer.u32(value);
    }
}

/// Refuse a canonical key that does not strictly follow the key before it.
///
/// One comparison against the previous key refuses a reordering and a repeat
/// together, in a single linear pass over a document the decoder does not
/// control. The alternative — searching what has already been read for a repeat
/// — is quadratic in the document's own length, and the document's length is the
/// caller's choice.
///
/// The two refusals are separate values because they are separate facts. Out of
/// order is a statement about the *encoding*, identical in every section, so the
/// section travels as a field. A repeat is a statement about the *data*, and
/// what it means depends on what the key indexes, so each caller supplies its
/// own.
fn require_ascending(
    section: CanonicalSection,
    previous: Option<&str>,
    key: &str,
    duplicate: impl FnOnce(String) -> PlanError,
) -> Result<(), PlanError> {
    let Some(previous) = previous else {
        return Ok(());
    };
    match key.cmp(previous) {
        core::cmp::Ordering::Greater => Ok(()),
        core::cmp::Ordering::Equal => Err(duplicate(key.to_owned())),
        core::cmp::Ordering::Less => Err(PlanError::NonAscendingCanonicalKeys {
            section,
            previous: previous.to_owned(),
            key: key.to_owned(),
        }),
    }
}

/// Refuse a selectivity-term run that is not strictly ascending.
///
/// The run is the domain of a **sum**, so it is a set and its order carries
/// nothing about the data. That is exactly why the order has to be required
/// rather than tolerated: `[0, 1]` and `[1, 0]` would otherwise be two encodings
/// of one plan, each digesting to that plan's single id, which is the
/// plan-to-bytes biconditional broken one nesting level below the section keys
/// [`require_ascending`] holds up.
///
/// A repeat is refused by its own name, by the law that function states: out of
/// order is a fact about the encoding, a repeat is a fact about the data — here,
/// one term counted twice into a total the arithmetic reached once.
///
/// Decided from the run alone, which is why it lives on the decode path. Whether
/// the indices address any term of the plan's own request is a different fact,
/// decidable only against [`Plan::request_terms`], and it is
/// [`Plan::certify`]'s.
fn require_ascending_terms(
    section: CanonicalSection,
    subject: &str,
    terms: &[u32],
) -> Result<(), PlanError> {
    for pair in terms.windows(2) {
        match pair[1].cmp(&pair[0]) {
            core::cmp::Ordering::Greater => {}
            core::cmp::Ordering::Equal => {
                return Err(PlanError::DuplicateSelectivityTerm {
                    section,
                    subject: subject.to_owned(),
                    request_term: pair[1],
                });
            }
            core::cmp::Ordering::Less => {
                return Err(PlanError::NonAscendingSelectivityTerms {
                    section,
                    subject: subject.to_owned(),
                    previous: pair[0],
                    request_term: pair[1],
                });
            }
        }
    }
    Ok(())
}

/// Read the per-stratum depths, which the encoding lists ascending by stratum.
///
/// The order is required rather than merely produced. The map this returns does
/// not preserve it — it does not need to, because [`write_depths`] sorts again —
/// but a decoder that accepted any order would accept as many distinct encodings
/// of one plan as the section has permutations, each digesting to that plan's
/// single id. A repeated stratum is refused for a sharper reason still: the map
/// would silently keep whichever depth arrived last.
pub(crate) fn read_depths(reader: &mut Reader<'_>) -> Result<FastMap<Iri, u32>, PlanError> {
    let count = reader.count()?;
    let mut depths = FastMap::with_capacity_and_hasher(count.min(1024), FastHasher::default());
    let mut previous: Option<Iri> = None;
    for _ in 0..count {
        let key = read_iri(reader, "stratum depth key")?;
        require_ascending(
            CanonicalSection::StratumDepths,
            previous.as_ref().map(Iri::as_str),
            key.as_str(),
            |stratum| PlanError::DuplicateStratumDepth { stratum },
        )?;
        let value = reader.u32()?;
        depths.insert(key.clone(), value);
        previous = Some(key);
    }
    Ok(depths)
}

/// Refuse a stratum whose snapshot row says anything other than its derivation.
///
/// The planner writes the row as a projection of `inputs`, so the two are equal
/// in any plan it emitted and this reads as a no-op there. It earns its keep on
/// the plans [`Plan::certify`] exists for: edited ones, forged ones, and ones
/// written by a build whose projection differed.
///
/// The dimensions are tested in the order [`depth_from`](crate::depth_from)
/// consumes them, so a plan disagreeing about several is named by the one
/// nearest the arithmetic — and the order is fixed rather than incidental, which
/// is what makes the reported dimension a function of the plan.
///
/// A missing row is a different fact from a wrong one and is refused separately:
/// one is a snapshot that forgot a subject, the other a snapshot that
/// contradicts one.
fn reconcile(
    stratum: &Iri,
    inputs: &DepthInputs,
    snapshot: &StatisticsSnapshot,
) -> Result<(), PlanError> {
    let Some(entry) = snapshot.entries.get_subject(stratum.as_str()) else {
        return Err(PlanError::DerivationWithoutStatisticsEntry {
            stratum: stratum.as_str().to_owned(),
        });
    };
    let disagreement = if entry.cardinality != inputs.cardinality {
        Some((
            StatisticsDimension::Cardinality,
            measurement(entry.cardinality),
            measurement(inputs.cardinality),
        ))
    } else if entry.selectivity_ppm != inputs.selectivity_ppm {
        Some((
            StatisticsDimension::SelectivityPpm,
            measurement(entry.selectivity_ppm),
            measurement(inputs.selectivity_ppm),
        ))
    } else if entry.selectivity_terms != inputs.selectivity_terms {
        Some((
            StatisticsDimension::SelectivityTerms,
            format!("{:?}", entry.selectivity_terms),
            format!("{:?}", inputs.selectivity_terms),
        ))
    } else {
        None
    };
    match disagreement {
        Some((dimension, snapshot, derivation)) => {
            Err(PlanError::StatisticsEntryContradictsDerivation {
                stratum: stratum.as_str().to_owned(),
                dimension,
                snapshot,
                derivation,
            })
        }
        None => Ok(()),
    }
}

/// Refuse a selectivity-term run that addresses a term the request does not
/// carry.
///
/// The run is written as indices into [`Plan::request_terms`], so an index past
/// the end of that list names nothing: the aggregate's domain becomes
/// unreadable, and the record that exists to make a sum checkable stops being
/// checkable. An **empty** run is legal and is the common case — a subject whose
/// selectivity nothing contributed to records `[]`, and every stratum planned
/// under an unbounded declaration or a silent provider is one of those.
///
/// It is decided here rather than on the decode path because it is not a fact
/// about one section of a document: it relates a record to the plan's request,
/// which is the kind of question [`Plan::certify`] exists to ask. Deciding it at
/// the decoder would also make a legal [`Plan`] value — every field of which is
/// public — one that its own canonical bytes could not be read back into.
fn require_addressable(
    subject: &str,
    terms: &[u32],
    request_terms: usize,
) -> Result<(), PlanError> {
    for index in terms {
        if *index as usize >= request_terms {
            return Err(PlanError::SelectivityTermOutOfRange {
                subject: subject.to_owned(),
                request_term: *index,
                request_terms,
            });
        }
    }
    Ok(())
}

/// One reported statistic, rendered for a refusal message.
///
/// An absent measurement renders as the word rather than as a number, because
/// "the provider measured nothing" and "the provider measured zero" are the two
/// facts this whole record exists to keep apart — and a message that printed
/// `0` for both would collapse them at the one moment a reader is trying to tell
/// which of them moved.
fn measurement(value: Option<u64>) -> String {
    value.map_or_else(|| "absent".to_owned(), |value| value.to_string())
}

/// Write the per-stratum derivations, sorted by stratum IRI.
///
/// The map is a [`BTreeMap`], so the sort is already the type's; the count and
/// the field order are what the encoding adds. Each record is the argument list
/// [`depth_from`](crate::depth_from) consumed, written in the order that
/// function reads it, so the bytes and the derivation tell the same story in the
/// same sequence.
fn write_derivations(writer: &mut Writer, derivations: &BTreeMap<Iri, DepthInputs>) {
    writer.u64(derivations.len() as u64);
    for (stratum, inputs) in derivations {
        write_iri(writer, stratum);
        writer.u64(inputs.declared);
        writer.option_u64(inputs.cardinality);
        writer.option_u64(inputs.selectivity_ppm);
        writer.u32_slice(&inputs.selectivity_terms);
        writer.option_u64(inputs.licensed_prefix);
    }
}

/// Read the per-stratum derivations written by [`write_derivations`].
///
/// The strata are required to arrive strictly ascending, which is the order the
/// [`BTreeMap`] this fills would impose anyway. Requiring it is what stops that
/// imposition from being a silent repair: a reordered document would decode to
/// the plan it is not an encoding of, and would have been accepted as one of
/// many spellings of a plan whose identity is supposed to be its bytes.
///
/// A repeated stratum is refused rather than collapsed by the map: two
/// derivations for one stratum are two explanations of one depth, and silently
/// keeping the last would let a forged plan carry an explanation the encoder
/// never wrote. It is refused as a repeated **derivation**, because that is the
/// record this decoder reads — a statistics subject is a different dimension of
/// the same plan, and naming it here would send a reader to inspect the snapshot
/// over a document whose snapshot is fine.
///
/// Each record's selectivity-term run is held to the same ascending law, by
/// [`require_ascending_terms`]: it is the domain of a sum, so its order says
/// nothing about the data and every permutation would otherwise be another
/// encoding of one plan.
fn read_derivations(reader: &mut Reader<'_>) -> Result<BTreeMap<Iri, DepthInputs>, PlanError> {
    let count = reader.count()?;
    let mut derivations = BTreeMap::new();
    let mut previous: Option<Iri> = None;
    for _ in 0..count {
        let stratum = read_iri(reader, "stratum derivation key")?;
        require_ascending(
            CanonicalSection::StratumDerivations,
            previous.as_ref().map(Iri::as_str),
            stratum.as_str(),
            |stratum| PlanError::DuplicateStratumDerivation { stratum },
        )?;
        let inputs = DepthInputs {
            declared: reader.u64()?,
            cardinality: reader.option_u64("derivation cardinality presence")?,
            selectivity_ppm: reader.option_u64("derivation selectivity presence")?,
            selectivity_terms: reader.u32_slice()?,
            licensed_prefix: reader.option_u64("derivation licensed prefix presence")?,
        };
        require_ascending_terms(
            CanonicalSection::StratumDerivations,
            stratum.as_str(),
            &inputs.selectivity_terms,
        )?;
        derivations.insert(stratum.clone(), inputs);
        previous = Some(stratum);
    }
    Ok(derivations)
}

/// Write the statistics snapshot: the provider's label and revision, then each
/// entry's subject, optional cardinality, optional selectivity and that
/// selectivity's term domain.
///
/// **The entries are not sorted here.** They arrive ascending because
/// [`StatisticsEntries`] establishes that on construction, which is where the
/// law belongs: a sort at the encoder makes the *bytes* a pure function of the
/// entries while leaving the *value* order-sensitive, so a descending snapshot
/// and its ascending twin would share an identity and compare unequal. The
/// encoder writes the sequence it is given, exactly as it does for
/// [`write_derivations`]'s [`BTreeMap`].
pub(crate) fn write_statistics(writer: &mut Writer, snapshot: &StatisticsSnapshot) {
    writer.string(&snapshot.source);
    writer.string(&snapshot.revision);
    writer.u64(snapshot.entries.len() as u64);
    for entry in &snapshot.entries {
        writer.string(&entry.subject);
        writer.option_u64(entry.cardinality);
        writer.option_u64(entry.selectivity_ppm);
        writer.u32_slice(&entry.selectivity_terms);
    }
}

/// Read the statistics snapshot written by [`write_statistics`].
///
/// An absent value stays absent: "the provider measured nothing" and "the
/// provider measured zero" are different facts, and a decoder that read the
/// first as the second would turn silence into a claim that no row matches.
/// That now holds for the cardinality as well as the selectivity — the two are
/// one rule, written once.
///
/// The subjects are required to arrive strictly ascending, which refuses a
/// reordering and a repeat in one linear pass. A repeated subject is refused by
/// name, by the same law a caller with a `Vec` is held to: two rows for one
/// subject are two answers to one question, and the decoder has no more basis
/// for picking between them than the constructor does. A *reordering* is refused
/// because the entries' order is established by [`StatisticsEntries`], so an
/// unordered document is not an encoding of any plan — accepting it would have
/// meant silently canonicalising bytes whose whole purpose is to be the plan's
/// identity.
///
/// Each row's selectivity-term run is held to that same ascending law, by
/// [`require_ascending_terms`], for the same reason and one nesting level in.
pub(crate) fn read_statistics(reader: &mut Reader<'_>) -> Result<StatisticsSnapshot, PlanError> {
    let source = reader.string("statistics source")?;
    let revision = reader.string("statistics revision")?;
    let count = reader.count()?;
    let mut entries: Vec<StatisticsEntry> = Vec::with_capacity(count.min(1024));
    for _ in 0..count {
        let subject = reader.string("statistics subject")?;
        require_ascending(
            CanonicalSection::StatisticsEntries,
            entries.last().map(|entry| entry.subject.as_str()),
            &subject,
            |subject| PlanError::DuplicateStatisticsSubject { subject },
        )?;
        let entry = StatisticsEntry {
            subject,
            cardinality: reader.option_u64("statistics cardinality presence")?,
            selectivity_ppm: reader.option_u64("statistics selectivity presence")?,
            selectivity_terms: reader.u32_slice()?,
        };
        require_ascending_terms(
            CanonicalSection::StatisticsEntries,
            &entry.subject,
            &entry.selectivity_terms,
        )?;
        entries.push(entry);
    }
    // Built through the constructor rather than around it, even though the loop
    // above has already proved what it checks. A decoder holding itself to the
    // value's own law is a decoder that cannot drift from it.
    Ok(StatisticsSnapshot {
        source,
        revision,
        entries: StatisticsEntries::new(entries)?,
    })
}
