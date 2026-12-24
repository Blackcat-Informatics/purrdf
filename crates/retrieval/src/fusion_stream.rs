// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The streaming fusion engine: verified-protocol Fagin NRA over exact fixed
//! point.
//!
//! Each stream contributes a monotone, non-increasing contribution sequence to
//! the candidates it carries. A candidate's fused score is the checked sum of
//! its contributions across strata; its lower bound `L(x)` is the sum of the
//! contributions seen so far and its upper bound `U(x)` adds the current head of
//! every stream that has not yet contributed to `x`. Fusion pulls greedily from
//! the highest-contribution head, maintains the threshold `T` over all heads,
//! and emits a candidate only when its score is final — no stream that could
//! still name it is open — and it provably outranks every other candidate and
//! every not-yet-seen item. Emitted candidates are removed, so the frontier
//! holds only the un-emitted candidates and never grows with how long the
//! streams are.
//!
//! Finality is a membership question and is asked as one
//! ([`FusionStream::is_final`]); `U(x)` compares candidates and is asked
//! nothing else. The two are not interchangeable: a live head of contribution
//! zero leaves `U(x)` equal to `L(x)` while the stream carrying it can still
//! name `x`.
//!
//! *Could* still name it is where the producer enters, and it may answer in two
//! ways.
//!
//! **Declaratively.** A stream that declared [`CandidateDomains::Within`] has
//! promised its candidates lie in named blocks of the candidate universe, so a
//! candidate outside those blocks is one it will never name — and waiting for
//! it would be waiting forever.
//!
//! **Observationally.** A stream that declared an [`ExclusionBasis`] can be
//! *asked*, per candidate, whether that candidate is out of its reach
//! ([`RankedStream::exclusion`]). An `Excluded` answer retires that stream's
//! claim on that one candidate, which is the case the declaration structurally
//! cannot reach: two producers over one block, both declaring the truth, whose
//! results never overlap. It retires the claim on what *this read* will assign;
//! where the index behind the stream attested it was short, the score interval
//! keeps charging the documents it is missing, because "I hold no entry for it"
//! is exactly what each of them would say.
//!
//! The membership test is therefore asked of the streams that can name `x` and
//! skipped for the streams that provably cannot — by promise or by answer, and
//! the conjunction of the two is spelled exactly once — which is a *smaller
//! quantifier*, not a weaker test: nothing about what a live stream owes a
//! candidate changes. A stream that then names a candidate its declaration
//! cannot reach is refused ([`ProtocolError::OutsideDeclaredDomain`]); one that
//! names a candidate it excluded broke an observation rather than a declaration
//! and is refused as [`ProtocolError::ExclusionContradicted`], so the refusal
//! blames the promise that was actually broken. A fusion whose streams declare
//! [`CandidateDomains::Unrestricted`] and no basis skips nothing and computes
//! exactly what it computed before either term existed. What the licence buys is
//! the reading: with neither half available, strata whose candidate sets do not
//! overlap are read to their ends however small the caller's top-k, because no
//! confirmation is ever coming and nothing can be asked. With the observational
//! half alone — domains undeclared, lookups answered — the read is not a drain:
//! it stops where the fused threshold licenses it to, which is a property of the
//! decay law and the weights and is flat in the streams' length.
//!
//! # The axiom under the licence, and where it is checked
//!
//! Both the skip and the threshold are sound under one axiom: the host's tags
//! **partition** the candidate universe, so a candidate lies in exactly one
//! block. That is a fact about the host's corpus, and it is checked rather than
//! assumed. Every row of a restricted stream names the block it was drawn from
//! ([`RowBlock`]); [`FusionStream::fetch`] holds that block against the stream's
//! own declaration; and [`FusionStream::pull`] holds it against the block an
//! earlier row placed the same candidate in, refusing the pair as
//! [`ProtocolError::CandidateInTwoBlocks`]. A candidate in two blocks is exactly
//! what would make the threshold under-count — the streams that reach one block
//! and the streams that reach the other are different sets — so it fails the
//! fusion instead of quietly reordering its answer. Verification reaches the rows
//! this fusion pulled and no further, which is the same limit the duplicate and
//! domain promises carry.
//!
//! The frontier is not the whole of what a fusion holds, and saying otherwise
//! would overstate it. De-duplicating a stream that declared
//! [`DuplicatePolicy::Allowed`] needs the set of items that stream has already
//! emitted, and that set is proportional to the rows **pulled**. The frontier
//! argument bounds exactly that: nothing here ever pulls a row it was not asked
//! for. Certifying the top `k` through [`FusionStream::next`] pulls what the
//! threshold argument requires and no more, and [`FusionStream::trailer`] pulls
//! nothing at all — it reports the state each stream is already in. A caller
//! that wants every row still pays for every row, because it asked for them one
//! at a time.
//!
//! A stream that declared [`DuplicatePolicy::Unique`] is not charged for a
//! per-row identity set — there is nothing to de-duplicate, so none is built
//! for it — and that set is the one structure here that grows with the rows
//! pulled rather than with the disagreement window. Declaring uniqueness
//! truthfully is therefore what makes a deep answer affordable, and
//! `fusion_frontier_alloc` measures the difference rather than asserting it.
//!
//! # What every fusion is charged, whatever any stream declared
//!
//! One entry per row **emitted**, in [`FusionStream`]'s `emitted` map: the
//! candidate's term and the set of stream indexes that named it. That is the
//! price of the answer invariant — *a fused answer never contains the same
//! entity twice* — and it is stated here rather than left to be discovered,
//! because it is the one cost that is not a stream's own declaration to avoid.
//!
//! It is charged against **emissions, not pulls**, and the difference is the
//! whole argument:
//!
//! * A bounded call — [`fuse`](crate::fuse) under a caller's
//!   [`TopK`](crate::TopK) — emits at most `k` rows, so the map holds at most
//!   `k` entries however long the streams are. The bound that already governs
//!   the answer governs this too, with no second knob.
//! * A caller that drains gets no asymptotic surprise either, because what
//!   enters the map is what *left* the frontier, and strictly smaller: a
//!   certified candidate's contribution vector and its lower bound are dropped
//!   and only the stream-index set survives, moved rather than rebuilt. Peak
//!   live bytes therefore do not grow by a term the frontier was not already
//!   paying.
//!
//! What the map is emphatically not is the retained-forever *per-stream*
//! identity set a [`DuplicatePolicy::Unique`] declaration buys its way out of.
//! That one grows with every row a stream emits, duplicated per stream; this
//! one grows with the rows the *fusion* returns, once for all strata together.

use core::borrow::Borrow;
use core::fmt;
use core::ops::Bound;
use purrdf_sparql_eval::{AdmittedMap, AdmittedOrderedSet};

use crate::score::{Precision, RawScore, Score};
use purrdf_sparql_eval::{
    CandidateDomains, DomainTag, DuplicatePolicy, ExclusionBasis, IndexGeneration, PfAttestation,
    RankFidelity, ServiceLevel,
};

use crate::canonical::Writer;
use crate::error::FusionError;
use crate::fusion_profile::FusionProfile;
use crate::id::{EVIDENCE_VERSION, EvidenceId, PlanId};
use crate::iri::{Iri, Term};
use crate::ranked_stream::{
    ExclusionVerdict, ProducerReceipt, ProtocolError, RankedRow, RankedStream, RowBlock,
};
use crate::reciprocal_rank::MonotoneDepth;

/// A candidate's identity in the frontier: its canonical term.
pub type CandidateId = Term;

/// The status of one producer in a fused trailer.
///
/// This mirrors [`ProducerReceipt`] but belongs to the answer: every producer
/// that contributed — and every applicable one that could not — keeps its own
/// status, so "all producers answered" and "one could not" stay distinguishable.
///
/// # `Exhausted` is the only READ ENDING that reports no stopper — and that is
/// not the same as a completeness claim
///
/// There are seven variants and exactly one of them says the rows ran out rather
/// than naming who stopped the read. Every other one names *who stopped it*, and
/// they are six different parties stopping it at six different places:
///
/// * [`Self::DepthReached`] — the **plan's depth** stopped the producer, at a
///   rank. The rows below it exist and were not looked at.
/// * [`Self::RowBoundReached`] — the producer's **own declared row bound** stopped
///   it, at a rank. Whether rows lie below that rank was not observable: this is
///   the producer that takes its depth as an argument, read to the number it
///   registered, so no row past it could be asked for. See
///   [`ProducerReceipt::RowBoundReached`] for why neither neighbour is true of it.
/// * [`Self::SuppliedQueryEnded`] — the **caller's own query text** stopped it, at a
///   rank. This layer bounded the outside of a text it did not write, so what that
///   text bounded inside itself, and therefore what it left unread, is not
///   observable. See [`ProducerReceipt::SuppliedQueryEnded`].
/// * [`Self::CeilingReached`] — a **contribution bound** stopped the read, at a
///   value in the profile's fixed-point space. Either the producer's own
///   declared bound or, far more often, the one a bounded fusion wrote down
///   when the caller's [`TopK`](crate::TopK) was satisfied.
/// * [`Self::TermsRejected`] — the **producer** stopped it before it began, by
///   declining the request terms it was handed.
/// * [`Self::ExecutionFailed`] — the **run** stopped it: the unit could not
///   execute at all.
///
/// A consumer therefore reads the read's ending by looking for one variant
/// rather than by eliminating the others, which is the property that makes this
/// vocabulary safe to extend: a read ending added later is incomplete by
/// construction instead of complete by omission.
///
/// # What `Exhausted` does NOT say, and where the missing half is
///
/// It says the producer emitted every row **its search produced**. Whether those
/// were every row that was **due** is a different question, and this enum cannot
/// answer it — the answer is the producer's declared
/// [`StreamContract::fidelity`](crate::StreamContract::fidelity), reported per
/// stratum in [`FusionTrailer::fidelities`] under the same key as the status.
/// The two are read together or not at all.
///
/// The gap is not hypothetical and it is not visible from here. An approximate
/// index whose beam stopped finding rows reports `Exhausted` with a perfectly
/// well-formed stream: contiguous ranks, an honest count, no error. It is
/// indistinguishable at this layer from a producer that genuinely held nothing
/// more, because the rows that would tell them apart are exactly the rows that
/// never arrived. Reading `Exhausted` alone as "everything that matches was
/// returned" is therefore wrong for any stratum whose producer declared
/// [`Completeness::Lossy`](crate::Completeness::Lossy) — and that stratum's own
/// vocabulary gives no warning, which is why the warning lives beside it.
///
/// `Exhausted { rows_emitted: 0 }` is the sharpest case. For an exhaustive
/// producer it means "I looked and found nothing". For a lossy one it means "my
/// search found nothing", which is an offer of candidates and never a
/// certification of absence.
///
/// ```
/// # use purrdf_retrieval::{ProducerStatus, FusionTrailer, Completeness};
/// # fn read(trailer: &FusionTrailer, stratum: &purrdf_retrieval::Iri) -> bool {
/// // The qualified reading: a status is a completeness claim only when the
/// // producer beside it promised to find everything.
/// let ran_out = matches!(trailer.statuses.get(stratum), Some(ProducerStatus::Exhausted { .. }));
/// let exhaustive = trailer
///     .fidelities
///     .get(stratum)
///     .is_some_and(|fidelity| !fidelity.may_omit());
/// ran_out && exhaustive
/// # }
/// ```
///
/// The first two are the pair most easily confused, and collapsing them would
/// lose the fact a consumer acts on. Both say "this stratum is not complete",
/// but they differ in who stopped the read and in what space the stopping point
/// is expressed — a rank the producer was handed as its depth, versus a
/// contribution the producer never saw. The remedy differs with them:
/// [`Self::DepthReached`] is answered by re-planning deeper, and
/// [`Self::CeilingReached`] by certifying further rows from the same streams.
/// Neither number converts into the other — a rank becomes a contribution only
/// under a profile, and a contribution does not become a rank again once
/// fixed-point decay has quantized two adjacent ranks to one value — so a
/// consumer handed the merged fact could only guess which knob to turn.
///
/// # Where each variant comes from
///
/// Six of the seven are the producer's own declaration, converted from the
/// receipt it returned through [`RankedStream::receipt`] — plus, for the strata
/// that never became a stream, the executor's report carried in by
/// [`FusionTrailer::completed_with`].
///
/// [`Self::CeilingReached`] has a second author, and only one meaning. It says
/// that reading stopped at a contribution bound rather than at the end of the
/// rows: everything at or above `bound` was read, and what lies below it was
/// not. A producer says it when it stops at a bound of its own. The fusion says
/// it when the caller's row bound stopped it reading a stream that still held
/// rows — see [`FusionStream::trailer`], which is where a bounded stop is
/// written down. Either way the claim is the same and it is falsifiable in the
/// same way: this stratum is not complete below `bound`. Draining the stream to
/// make it say [`Self::Exhausted`] instead would be both a lie about the answer
/// and the end of the memory bound that makes top-k fusion worth having.
///
/// [`Self::TermsRejected`] has exactly one author, the producer, and it is
/// deliberately not minted anywhere else. A producer that accepts none of the
/// request's terms is rejected at planning
/// ([`RejectionReason::NoAcceptedTerm`](crate::RejectionReason)) and so compiles
/// no unit to run: it has no stratum in the answer to report under, and the
/// per-term fact that nothing served a term is reported per term instead, in
/// [`Plan::unserved_terms`](crate::Plan::unserved_terms). Minting a stratum
/// status from that would report one fact twice, in two shapes that could
/// disagree. What the variant is for is the producer that *was* handed terms and
/// declined them: "I did not look" and "I looked and found nothing"
/// ([`Self::Exhausted`] with no rows) are different answers, and a caller
/// composing [`RankedStream`] producers by hand through [`fuse`](crate::fuse)
/// can say either. The fusion engine validates the claim against the rows the
/// stream actually emitted, so it cannot be used to hide them.
///
/// [`Self::DepthReached`] has exactly one author too, the producer, and it is
/// the only ending in this enum that fusion has no way of observing for itself:
/// a stream that stops at its depth and a stream that stops because it ran out
/// look identical from here — both simply stop yielding rows. So it is believed
/// where it is stated and checked where it is checkable: fusion verifies the
/// rank against the rows it actually pulled
/// ([`ProtocolError::ForgedReceipt`]) and takes the producer's word for the
/// rows it says it did not look at, which is the only party that knows.
///
/// [`RankedStreamImpl`](crate::RankedStreamImpl), this crate's own executor
/// stream, materializes its rows and declares [`Self::Exhausted`]; a unit that
/// cannot run at all becomes [`Self::ExecutionFailed`].
///
/// # What is deliberately not in this enum: an incomplete index
///
/// A producer whose index was short — a shard that failed to load, a segment
/// mid-rebuild, a replica that has not caught up — has *not* described a read
/// ending, and it gets no variant here. That fact is true of the invocation
/// from the instant it opened and stays true however the read then ends, so it
/// travels as an attestation instead
/// ([`RankedStream::attestation`], reported in
/// [`FusionTrailer::attestations`]), pinned at `open` before a row is pulled.
///
/// The reason is not taxonomy, it is survival. Terminal statuses are
/// overwritten by a bounded stop: a fusion that satisfies its
/// [`TopK`](crate::TopK) writes [`Self::CeilingReached`] over every stream it
/// stopped, and a stream it stopped never returns a receipt at all. An
/// incompleteness held as a terminal status would therefore be destroyed
/// exactly in the runs where it mattered most — the bounded ones — and the
/// answer would name the bound while silently losing the hole beneath it.
/// Pinned at open, both facts reach the trailer together.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProducerStatus {
    /// The producer emitted every row **its search produced**, and stopped
    /// because there were no more rather than because something stopped it.
    ///
    /// Whether those were every row that was *due* is a separate fact, carried
    /// separately: see this type's header, and
    /// [`FusionTrailer::fidelities`] under the same stratum key. For a producer
    /// that declared [`Completeness::Lossy`](crate::Completeness::Lossy) this
    /// status is an offer of what the search found, never a certification that
    /// nothing else matched.
    Exhausted {
        /// How many rows it emitted.
        rows_emitted: u64,
    },
    /// The producer stopped at the depth it was given, and more rows existed.
    ///
    /// The mirror of [`ProducerReceipt::DepthReached`], verified: `rank` is the
    /// last rank the producer emitted, and fusion has checked it against the
    /// rows it actually pulled. Ranks one through `rank` were read; nothing
    /// below `rank` was looked at.
    ///
    /// Authored by the producer, in **rank** space — which is what separates it
    /// from [`Self::CeilingReached`], authored (usually) by fusion in
    /// contribution space. See this type's header for why the two are not one
    /// variant.
    DepthReached {
        /// The last positive rank pulled, independent of the emitted-row count.
        rank: u64,
    },
    /// The producer stopped at the row bound it had itself declared, so whether
    /// anything lay below that rank could not be observed.
    ///
    /// The mirror of [`ProducerReceipt::RowBoundReached`], verified the same way
    /// [`Self::DepthReached`] is: `rank` is the last rank the producer emitted and
    /// fusion has checked it against the last rank it actually pulled. Unlike
    /// `DepthReached` it claims nothing about rows below that rank — the read could
    /// not be taken one row further to find out, which is the whole of what this
    /// ending reports.
    RowBoundReached {
        /// The last positive rank pulled, independent of the declared row bound.
        rank: u64,
    },
    /// The stream ran a query text a caller supplied rather than one this layer
    /// rendered, so what stopped the read — and what it left unread — was not
    /// observable.
    ///
    /// The mirror of [`ProducerReceipt::SuppliedQueryEnded`], verified the way
    /// [`Self::DepthReached`] is: `rank` is the last rank the stream emitted and fusion
    /// has checked it against the rows it actually pulled. Like
    /// [`Self::RowBoundReached`] it claims nothing about rows below that rank; unlike
    /// it, the party that cut the read is the caller that wrote the query, and the
    /// honest remedy is to run the query [`compile`](crate::compile) renders.
    SuppliedQueryEnded {
        /// The last positive rank pulled, independent of row count. Zero for a stream that emitted nothing.
        rank: u64,
    },
    /// Reading stopped at a contribution bound rather than at the end of the
    /// rows. Declared by the producer, or written down by a fusion the caller's
    /// row bound stopped; see this type's header.
    CeilingReached {
        /// The inclusive bound at which it stopped: every row at or above this
        /// contribution was read, and the rows below it were not.
        bound: Score,
    },
    /// The producer could not run.
    ExecutionFailed {
        /// A human-readable reason, carried verbatim.
        reason: crate::ProducerReason,
    },
    /// The producer declined the request terms it was handed. Declared by the
    /// producer itself; see this type's header.
    TermsRejected,
}

impl purrdf_hash::error::StructuredError for ProducerStatus {
    purrdf_hash::error_visit! {
        Exhausted { rows_emitted } => "retrieval-producer-exhausted" { "rows_emitted" => Unsigned(u128::from(*rows_emitted)) },
        DepthReached { rank } => "retrieval-producer-depth-reached" { "rank" => Unsigned(u128::from(*rank)) },
        RowBoundReached { rank } => "retrieval-producer-row-bound-reached" { "rank" => Unsigned(u128::from(*rank)) },
        SuppliedQueryEnded { rank } => "retrieval-producer-supplied-query-ended" { "rank" => Unsigned(u128::from(*rank)) },
        CeilingReached { bound } => "retrieval-producer-ceiling-reached" { "bound" => Record(bound) },
        ExecutionFailed { reason } => "retrieval-producer-execution-failed" { "reason" => Record(reason) },
        TermsRejected => "retrieval-producer-terms-rejected" {},
    }
}

impl ProducerStatus {
    fn clone_admitted(
        &self,
        workspace: &purrdf_sparql_eval::WorkspaceCapability,
    ) -> Result<Self, purrdf_sparql_eval::EvalError> {
        match self {
            Self::ExecutionFailed { reason } => Ok(Self::ExecutionFailed {
                reason: reason.clone_admitted(workspace)?,
            }),
            _ => Ok(self.clone()),
        }
    }
    pub(crate) fn evaluation(
        error: purrdf_sparql_eval::EvaluationFailure,
        workspace: &purrdf_sparql_eval::WorkspaceCapability,
    ) -> Result<Self, purrdf_sparql_eval::EvalError> {
        Ok(Self::ExecutionFailed {
            reason: crate::ProducerReason::evaluation(error, workspace, |cause| {
                workspace.authored_text(cause)
            })?,
        })
    }

    pub(crate) fn protocol(
        error: ProtocolError,
        workspace: &purrdf_sparql_eval::WorkspaceCapability,
    ) -> Result<Self, purrdf_sparql_eval::EvalError> {
        Ok(Self::ExecutionFailed {
            reason: crate::ProducerReason::protocol(error, workspace)?,
        })
    }

    /// Preserve a native-authored failure spelling with its original grant.
    pub(crate) fn failed_admitted(
        reason: &(impl fmt::Display + ?Sized),
        workspace: &purrdf_sparql_eval::WorkspaceCapability,
    ) -> Result<Self, purrdf_sparql_eval::EvalError> {
        Ok(Self::ExecutionFailed {
            reason: workspace.authored_text(reason)?.into(),
        })
    }
}

impl From<ProducerReceipt> for ProducerStatus {
    /// Carry a producer's own terminal declaration into the fused trailer,
    /// variant for variant.
    ///
    /// The two enums are deliberately separate types for the same six facts:
    /// a [`ProducerReceipt`] is what a producer *claims* on the input protocol,
    /// and a [`ProducerStatus`] is what the trailer *reports* after fusion has
    /// checked that claim against the rows it actually pulled. Keeping them
    /// apart is what stops an unverified claim from being mistaken for a
    /// verified one at the type level. The conversion is total and lossless, so
    /// nothing a producer said is reworded on the way through.
    ///
    /// Not every status arrives this way, and that is the other half of keeping
    /// the types apart: a stream the caller's row bound stopped never returned
    /// a receipt at all, so the fusion records its
    /// [`ProducerStatus::CeilingReached`] directly rather than mint a
    /// [`ProducerReceipt`] the producer never uttered.
    fn from(receipt: ProducerReceipt) -> Self {
        match receipt {
            ProducerReceipt::Exhausted { rows_emitted } => Self::Exhausted { rows_emitted },
            ProducerReceipt::DepthReached { rank } => Self::DepthReached { rank },
            ProducerReceipt::RowBoundReached { rank } => Self::RowBoundReached { rank },
            ProducerReceipt::SuppliedQueryEnded { rank } => Self::SuppliedQueryEnded { rank },
            ProducerReceipt::CeilingReached { bound } => Self::CeilingReached { bound },
            ProducerReceipt::ExecutionFailed { reason } => Self::ExecutionFailed { reason },
            ProducerReceipt::TermsRejected => Self::TermsRejected,
        }
    }
}

/// One fused row: a candidate with its fused score and its provenance.
///
/// `contributions` names, for every stratum the candidate surfaced in, the
/// 1-based rank and the contribution that stratum made. Their checked sum is
/// `score` — exact over the strata that answered, and an estimate where one of
/// them could not name every row that was due, whether because its index was
/// short or because its search is approximate (see
/// [`FusionTrailer::exactness`] for the verdict and [`Self::interval`] for this
/// row's own error bounds, in both directions). `threshold_witness` is the
/// global threshold in force when the row was certified, so a reader can replay
/// the certification — over the streams **as emitted**, which is the whole of
/// what it witnesses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FusedRow {
    /// Full-order certification evidence under a caller-key law.
    pub order_witness: Option<crate::OrderWitness>,
    /// The candidate, in its canonical term lexical — `<http://example.org/doc>`,
    /// `"lex"@en`, `<<( s p o )>>`.
    ///
    /// That is the same spelling
    /// [`RequestTerm::EntitySeed`](crate::RequestTerm::EntitySeed) takes, so a
    /// fused row can be handed straight back as the seed of a follow-up request.
    pub entity: Term,
    /// The fused score: the checked sum of the contributions in
    /// [`Self::contributions`], exact over the strata that answered.
    ///
    /// The arithmetic is exact and always was — every summand is a checked
    /// fixed-point value the engine re-derived itself — but arithmetic is not
    /// the whole of the claim. Whether this number is the candidate's *whole*
    /// score depends on whether every stratum that could have contributed to it
    /// had every row that was due to contribute, and that is a fact about the
    /// producers, not about the sum.
    ///
    /// # The error runs in BOTH directions
    ///
    /// A stratum that fails to name a row — because its shard was missing, or
    /// because its search is approximate — does two things at once, and only
    /// the first is obvious. The candidate that row belonged to is summed
    /// without that contribution and scores **lower** than it should. And
    /// ordinal renumbering can move later rows to better ranks and raise their
    /// contributions, so named candidates may score **higher** than they should.
    /// Faithful shared-rank producers may instead retain their original ranks;
    /// the same conservative bounds remain valid in either case.
    ///
    /// Calling such a score a "lower bound" is therefore right about the first
    /// and wrong about the second, which is worse than saying nothing: a
    /// consumer acting on the name would be confidently wrong in the one
    /// direction it was told not to look.
    ///
    /// So this field is not an unconditional exactness claim, and reading it as
    /// one is the very fault this protocol exists to prevent — a bound on the
    /// read silently becoming a value. Two fields say which reading applies.
    /// [`FusionTrailer::exactness`] says it once for the answer:
    /// [`ScoreExactness::Exact`] when no stratum declared itself degraded on
    /// either axis — the narrower true thing, and not a certificate that every
    /// index was whole — [`ScoreExactness::Estimated`] naming the responsible
    /// strata on each side otherwise. [`Self::interval`] says it for this row, with numbers. This
    /// is the same refusal to overstate that the row list itself already makes:
    /// a returned row is never a completeness claim, and the trailer is where
    /// completeness is asserted.
    ///
    /// [`Self::threshold_witness`] certifies the *order* under the scores that
    /// were summed, and it stays replayable either way — it is a fact about
    /// this fusion's own arithmetic. It does not, and cannot, certify that the
    /// summands were all the summands there were.
    pub score: Score,
    /// Per-stratum provenance: `(stratum, rank, contribution)`.
    pub contributions:
        purrdf_sparql_eval::SharedWorkspace<purrdf_sparql_eval::AdmittedVec<(Iri, u64, Score)>>,
    /// Where this row's **true** score lies, given what its producers declared.
    ///
    /// [`Self::score`] is the exact sum of the contributions that arrived;
    /// this says how far the contributions that did *not* arrive, and the ones
    /// that arrived at a better rank than they earned, could have moved it.
    /// Both terms are zero when every stratum in the fusion was exhaustive, so
    /// an answer over undegraded producers reads exactly as it always did.
    pub interval: ScoreInterval,
    /// The threshold in force when this row was certified.
    ///
    /// # What it certifies, and over which streams
    ///
    /// The order it witnesses is this fusion's own, over the streams **as
    /// emitted**. That is the whole of the claim, and it is unchanged by a
    /// degraded producer: the arithmetic is replayable either way. What it does
    /// not witness — and never could — is that the emitted streams were the
    /// streams the producers owed. When a stratum declared
    /// [`Completeness::Lossy`](crate::Completeness::Lossy), a candidate it never
    /// named could have been due above this threshold, so the threshold bounds
    /// the unseen only among rows the producers actually offered.
    /// [`Self::interval`] carries the size of that gap, and
    /// [`FusionTrailer::certain_prefix`] is where it is turned into an answer
    /// about membership.
    pub threshold_witness: Score,
}

/// What one stratum's rank resolution actually cost this fusion.
///
/// [`PlannedResolution`](crate::PlannedResolution) answers the same question at
/// the waist, from the depth a plan records, before anything runs. This answers
/// it from the rows that were really pulled. They differ whenever a top-k
/// certified early — and that gap is the point, because a bound a fusion never
/// reached cost it nothing.
///
/// Every field is as of the moment [`FusionStream::trailer`] was called. That
/// method does not consume the fusion, so a caller that reads a trailer and
/// keeps pulling will see these numbers grow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StratumResolution {
    /// The producer's declared progression, read before its first row.
    pub rank_law: purrdf_sparql_eval::RankLaw,
    /// Physical ranked rows pulled, including declared duplicate identities.
    pub rows_pulled: u64,
    /// Adjacent rows deliberately sharing a producer rank, independently of rounding.
    pub shared_ranks_observed: u64,
    /// Where this profile stops separating adjacent ranks in this stratum.
    ///
    /// A property of the law, identical to what
    /// [`FusionProfile::monotone_depth`](crate::FusionProfile::monotone_depth)
    /// reports, and independent of how deep this particular run read.
    pub separation: MonotoneDepth,
    /// The highest 1-based rank this fusion actually pulled from the stream.
    ///
    /// This equals the row count for ordinal streams. Shared ranks may repeat
    /// or skip values, so [`Self::rows_pulled`] reports their physical read cost.
    ///
    /// Zero means exactly one thing: this stream ended without ever emitting a
    /// row. It does not mean the stream went unread. Producing a trailer
    /// requires a terminal status per producer, which requires pulling from
    /// every stream until it yields either its first row or its receipt — so a
    /// [`TopK`](crate::TopK) of zero still reports its first rank here for every stream
    /// that has a first row to give, and a stream that has none is reported at
    /// zero after being asked.
    ///
    /// Read together with [`Self::rows_pulled`] when measuring read cost.
    /// Zero does not mean "untouched": the stream was pulled from
    /// either way, and what differs is only whether it had anything to hand
    /// back.
    pub ranks_pulled: u64,
    /// Adjacent ranks whose contributions this fusion could not tell apart.
    ///
    /// Counted by direct observation on every row, not inferred by comparing
    /// `ranks_pulled` against `separation`. A non-zero count is proof this run
    /// entered the range where the fused score stops ordering; zero is proof it
    /// did not. Nothing is wrong when it is non-zero — those ranks are ordered
    /// by the tie-break's later keys instead — but a caller that needs its
    /// answer ordered by score alone has its answer here.
    pub collisions_observed: u64,
    /// How many **exclusion lookups** this fusion made against this stratum.
    ///
    /// Its own field, beside [`Self::ranks_pulled`] and never folded into it,
    /// because it counts a different read of a different query. `ranks_pulled`
    /// is sorted access — how far down this producer's ranking the answer
    /// needed to go — and the whole value of a trailer that reports it is that a
    /// caller can compare it against the depth the plan recorded. A lookup is
    /// random access: one prepared point query against the same producer,
    /// answering *do you hold this one* rather than *what is next*. Adding them
    /// together would report a stratum as having been read deeper than it was
    /// and would break `FusionStream::finish`'s receipt check, which measures
    /// the producer's own declared row count against the rows fusion pulled.
    ///
    /// Zero for every stratum whose producer declared
    /// [`ExclusionBasis::Unavailable`], which is every stratum of every fusion
    /// that ran before lookups existed.
    pub exclusion_lookups: u64,
    /// How many rows the read behind this stratum's stream actually returned,
    /// or `None` where the stream reports no read to count.
    ///
    /// **The cost, beside the consumption.** [`Self::ranks_pulled`] is what this
    /// fusion *consumed*; this is what the producer's read *cost* to make. They
    /// can be far apart and the gap is the whole subject: read materialised
    /// ([`execute`](crate::execute)), a plan whose depth the planner could not
    /// narrow produces its declared length before the fusion pulls its first
    /// rank, and a top-k that certifies inside the first handful of ranks leaves
    /// the rest read and unused. Reported beside the rank rather than instead of
    /// it, because a narrowing judged by `ranks_pulled` alone is judged by the
    /// counter it was built to lower.
    ///
    /// **Taken when the fusion stops.** [`search`](crate::search) reads every
    /// stratum it rendered on demand — one invocation, opened at the planned
    /// depth and read one row per pull — so a stratum's read costs exactly the
    /// rows its fusion asked for, plus the probe row past the planned depth when
    /// the fusion read that far. The figure is therefore read off the stream at
    /// the trailer ([`RankedStream::settle`](crate::RankedStream::settle)), the
    /// instant that cost is final, and never before the first pull, when an
    /// on-demand read has produced nothing yet.
    ///
    /// `None` is "this stream reports no read", not "this stream read nothing":
    /// see
    /// [`RankedStream::rows_materialised`](crate::RankedStream::rows_materialised)
    /// for why a stream with no materialised read behind it says so rather than
    /// answering zero.
    pub rows_materialised: Option<u64>,
}

/// How many cost counters one stratum of an observed resolution carries.
///
/// The length of [`StratumResolution::counters`], named so the array type states
/// it once rather than as a bare literal a reader has to count.
pub const OBSERVED_COUNTER_COUNT: usize = 7;

/// One named cost counter of a [`StratumResolution`], as every surface that
/// reports a trailer spells it.
///
/// # Why the counters are produced here, once
///
/// The observed resolution is written out in more than one place — as text by
/// [`observed_resolution`](crate::observed_resolution), and as a keyed mapping by
/// every language binding that hands a trailer to a host. Each of those used to
/// pick the fields out of the struct itself, which let a counter added to the
/// struct reach one surface and silently miss another: the missing one would
/// still render, still pass its tests, and simply never tell its readers what
/// the new counter says the answer cost. [`StratumResolution::counters`] is the
/// one place the fields are read, by an exhaustive destructuring that stops
/// compiling when a field is added, and every surface renders what it returns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ObservedCounter {
    /// The counter's name, identical on every surface that reports it.
    pub name: &'static str,
    /// What the trailer holds for it.
    pub reading: CounterReading,
}

/// What a trailer holds for one [`ObservedCounter`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CounterReading {
    /// A number: a count this run took, or a rank the law fixes.
    Number(u64),
    /// No number exists, and `word` says why in the spelling a text surface
    /// writes in its place.
    ///
    /// Two counters can be absent, for two different reasons, and neither is
    /// spelled as a digit because neither is a measurement: `beyond-any-plan`
    /// for a separation that never stops inside an expressible depth, and
    /// `unreported` for a stream with no materialised read behind it. A surface
    /// with a native absence (a Python `None`) writes that instead of the word.
    Absent {
        /// The text a surface writes where the number would be.
        word: &'static str,
    },
}

impl StratumResolution {
    /// Every cost counter this stratum's resolution carries, named, in the one
    /// fixed order every surface reports them in.
    ///
    /// The order is rows pulled, shared ranks observed, separation, highest
    /// rank pulled, quantization collisions, exclusion lookups and materialised
    /// rows. Physical work and declared rank progress remain separate.
    /// See [`ObservedCounter`] for why measured fields are read only here.
    #[must_use]
    pub fn counters(&self) -> [ObservedCounter; OBSERVED_COUNTER_COUNT] {
        // Exhaustive on purpose: a field added to the struct is a compile error
        // here until it is given a name and a place in the array, and from here
        // it reaches every surface at once.
        let Self {
            // A declaration, rather than a measured cost counter.
            rank_law: _,
            rows_pulled,
            shared_ranks_observed,
            separation,
            ranks_pulled,
            collisions_observed,
            exclusion_lookups,
            rows_materialised,
        } = *self;
        [
            ObservedCounter {
                name: "rows_pulled",
                reading: CounterReading::Number(rows_pulled),
            },
            ObservedCounter {
                name: "shared_ranks_observed",
                reading: CounterReading::Number(shared_ranks_observed),
            },
            ObservedCounter {
                name: "separates_to",
                reading: separation.rank().map_or(
                    CounterReading::Absent {
                        word: "beyond-any-plan",
                    },
                    CounterReading::Number,
                ),
            },
            ObservedCounter {
                name: "ranks_pulled",
                reading: CounterReading::Number(ranks_pulled),
            },
            ObservedCounter {
                name: "collisions_observed",
                reading: CounterReading::Number(collisions_observed),
            },
            ObservedCounter {
                name: "exclusion_lookups",
                reading: CounterReading::Number(exclusion_lookups),
            },
            ObservedCounter {
                name: "rows_materialised",
                reading: rows_materialised.map_or(
                    CounterReading::Absent { word: "unreported" },
                    CounterReading::Number,
                ),
            },
        ]
    }
}

/// Where a row's true score lies, given what its producers declared.
///
/// [`ScoreExactness`] answers the same question once for the whole answer;
/// this answers it for one row, with numbers. The two are consistent by
/// construction: a fusion whose exactness is [`ScoreExactness::Exact`] emits
/// only [`Self::Bounded`] rows with both terms zero.
///
/// # Why a per-row answer is computable when a per-row CAUSE is not
///
/// Knowing *which particular* candidates a degraded stratum failed to name
/// would mean knowing what it did not look at, which nobody has. Knowing *how
/// much* such a stratum could have moved a given candidate is a different
/// question, and the fusion engine already holds every term of it: which
/// streams have named this candidate, which of the rest could still name it
/// under their declared domains, and what each of those is currently offering.
/// This reads those terms; it computes no new ones and changes no decision.
///
/// # It is a bound on the SCORE, not a statement about membership
///
/// A row outside a tighter bound is not excluded from the answer and a row
/// inside one is not guaranteed a place in it. Use
/// [`FusionTrailer::certain_prefix`] for the membership question, which is what
/// these intervals are the input to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScoreInterval {
    /// `true_score` lies in `[score - inflation, score + deficit]`.
    ///
    /// Both terms are zero when no stratum in this fusion declared a loss, which
    /// is the ordinary case and the one every answer had before this existed.
    Bounded {
        /// How much a degraded stratum could still have ADDED to this row.
        ///
        /// Summed over the streams that have not named this candidate and whose
        /// declared domains do not rule it out — the same `Dom(x)` narrowing the
        /// engine's own certification bound takes, and taken here for the same
        /// reason: a stream that provably cannot name this candidate could not
        /// have withheld anything from it, so charging it would inflate the
        /// bound with a contribution that was never possible.
        ///
        /// A stream still holding rows contributes its current head, which is
        /// the most it can now offer. A stream that declared itself
        /// [`Completeness::Lossy`](crate::Completeness::Lossy) — or attested a
        /// short index — contributes its rank-one contribution instead, because
        /// a row it never found could have been due at any rank, including the
        /// first.
        ///
        /// A stream that answered `Excluded` for this candidate is skipped like
        /// one whose domains rule it out, with one exception: an index attested
        /// short still contributes its rank-one residual, because its "I hold
        /// no entry for it" is exactly what a document it is missing would say.
        deficit: Score,
        /// How much a degraded stratum could have OVER-contributed to this row.
        ///
        /// This is the term a one-sided reading misses. Reciprocal-rank fusion
        /// scores by rank alone, so deleting rows and renumbering ordinal ranks
        /// can increase later contributions. Faithful shared-rank producers may
        /// retain their original ranks instead. For a named candidate the true rank is
        /// therefore at least the emitted rank and the true contribution lies
        /// in `[0, emitted]` — so the whole emitted contribution is what could
        /// be spurious, and that is what is summed here.
        ///
        /// Zero for a row no degraded stratum named, and zero for every row
        /// when every stratum was exhaustive.
        inflation: Score,
    },
    /// A stratum whose declared order is
    /// [`OrderFidelity::Perturbed`](crate::OrderFidelity::Perturbed) named this
    /// row, so no finite bound on its score exists.
    ///
    /// Every bound above rests on one inequality — a named row's true rank is at
    /// least its emitted rank — and a producer comparing approximated values
    /// breaks exactly that: it can rank a row it found *better* than the row was
    /// due. There is no number to report, and reporting one anyway would be the
    /// fabrication this protocol exists to prevent. The responsible strata are
    /// named so the fact stays actionable.
    Unbounded {
        /// The strata that named this row and declared a perturbed order, in
        /// canonical stratum order.
        perturbed: purrdf_sparql_eval::SharedWorkspace<AdmittedOrderedSet<Iri>>,
    },
}

/// Whether the fused scores in an answer are the scores, or estimates whose
/// error this answer bounds.
///
/// A fused score is the checked sum of a candidate's contributions across
/// strata. The arithmetic is exact in every case; what varies is whether the
/// summands were the summands there were, and whether each was the summand it
/// should have been.
///
/// # The error is TWO-SIDED, and reading it as one-sided is the trap
///
/// Reciprocal-rank fusion discards score magnitude: a contribution is a
/// function of `(decay rule, K, weight, rank)` and of nothing else. So a
/// stratum that fails to name a row can also inflate other contributions:
/// deleting rows and renumbering ordinal ranks can promote later candidates.
/// Faithful shared-rank producers may retain their original ranks; the same
/// conservative bounds cover both cases. This is the mechanism the
/// producer contract names for a filter that deletes and renumbers rows, and a
/// [`Completeness::Lossy`](crate::Completeness::Lossy) search is that deletion arriving by another route.
///
/// A candidate the short stratum **missed** can be summed too LOW, and a
/// candidate it **named** can be summed too HIGH. Calling the result a "lower
/// bound" would be right about the first and wrong about the second, and a
/// consumer acting on it would be confidently wrong in the direction the name
/// told it not to look. Both sides are named here, and
/// [`FusedRow::interval`] carries the size of each per row.
///
/// # What is still true when this is [`Self::Estimated`]
///
/// The rows are real rows, in this fusion's own certified order over the
/// contributions it did receive, and the arithmetic that produced them is
/// replayable. What cannot be concluded is that a row absent from the answer
/// would have stayed absent, or that the emitted order would have survived the
/// contributions that never arrived. Refusing to answer at all would be the
/// mirror error: a degraded stratum still produced real rows, and a caller that
/// knows the error is bounded can use them.
///
/// # Why a bounded read does not land here
///
/// A stratum stopped at its depth or at a contribution ceiling also failed to
/// name rows — and it stays [`Self::Exact`]. The difference is not size, it is
/// **whether the shortfall is already described by the stratum's own reported
/// status**. [`ProducerStatus::DepthReached`] states the rank it stopped at and
/// [`ProducerStatus::CeilingReached`] states the bound, so a consumer reading
/// [`FusionTrailer::statuses`] already knows what was left unread, and can undo
/// it by reading deeper. A lossy search and a short index announce nothing in
/// the status — `Exhausted` is what both report — and no amount of further
/// reading recovers what they did not find.
///
/// Widening this verdict to "any shortfall at all" would therefore mark nearly
/// every bounded fusion inexact, which is both useless and false to the
/// invariance [`FusionTrailer::exactness`] documents: a caller that reads
/// deeper must not see this value move.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScoreExactness {
    /// Every handed stream was complete and order-faithful so far as it
    /// declared, and none attested a short index, so each score is the exact sum
    /// of every contribution that was due.
    ///
    /// Not a certificate that every index was whole and every search
    /// exhaustive. Producers attest nothing about wholeness unless they are
    /// short ([`ServiceLevel::Undeclared`] is silence and there is no `Whole`
    /// variant), so this says the narrower true thing: **no stratum in this
    /// fusion declared itself degraded on any axis.** It is the strongest claim
    /// the seam can carry, and reading it as more would put words in the mouth
    /// of every producer that stayed silent.
    Exact,
    /// At least one stratum could not name every row that was due, or could not
    /// be trusted to name rows at the rank they earned, so each score is an
    /// estimate rather than a value.
    ///
    /// The per-row size of the error is in [`FusedRow::interval`]; the sets
    /// below name which strata are responsible, so the fact stays actionable
    /// rather than being a flag. A caller reads each one's verbatim reason out
    /// of [`FusionTrailer::fidelities`] or [`FusionTrailer::attestations`] under
    /// the same key.
    Estimated {
        /// Strata that may have withheld a contribution, so a candidate's true
        /// score could be **higher** than the one reported.
        ///
        /// Exactly the [`Completeness::Lossy`](crate::Completeness::Lossy) declarers and the
        /// [`ServiceLevel::Incomplete`] attesters, in canonical stratum order.
        /// The two arrive by different routes and have opposite remedies — a
        /// short index is rebuilt, an approximate search is not — which is why
        /// they stay separately readable under their own keys rather than being
        /// merged into one cause here.
        deficit: purrdf_sparql_eval::SharedWorkspace<AdmittedOrderedSet<Iri>>,
        /// Strata that may have over-contributed, so a candidate's true score
        /// could be **lower** than the one reported.
        ///
        /// The same strata as [`Self::Estimated::deficit`], and that is not a
        /// redundancy — it is the rank-compaction consequence spelled where a
        /// consumer will look for it. A stratum that omits a row promotes every
        /// row behind it, so the identical declaration produces both effects and
        /// a consumer that handled only one would be wrong half the time. The
        /// two sets are carried separately because a future cause need not
        /// produce both: a stratum stopped early withholds without promoting,
        /// and would belong in one set alone.
        inflation: purrdf_sparql_eval::SharedWorkspace<AdmittedOrderedSet<Iri>>,
        /// Strata whose declared order is [`OrderFidelity::Perturbed`](crate::OrderFidelity::Perturbed), for
        /// which **no finite bound on the error exists at all**.
        ///
        /// A producer that compares approximated values can rank a row it found
        /// better than that row was due, so the inequality every bound here
        /// rests on — a named row's true rank is at least its emitted rank —
        /// does not hold for it. There is no number to report, and inventing one
        /// would be the fabrication this whole protocol exists to prevent, so
        /// the strata are named and [`FusedRow::interval`] says
        /// [`ScoreInterval::Unbounded`] for every row they touched.
        ///
        /// Empty for every producer this workspace ships today: an HNSW graph
        /// compares exact distances and fails only to visit, which is lossy but
        /// faithful. A quantized index would populate it.
        unbounded: purrdf_sparql_eval::SharedWorkspace<AdmittedOrderedSet<Iri>>,
    },
}

/// The terminal report of a fusion: every producer's status, what their indexes
/// attested, and all three identities.
///
/// The trailer is the only place completeness may be asserted. A consumer that
/// read a prefix and stopped holds evidence the answer is incomplete; nothing
/// mid-stream entitles it to claim otherwise.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FusionTrailer {
    /// Caller-key snapshot identities and remaining source bounds, absent for
    /// the built-in ordering law.
    pub ordering: Option<
        purrdf_sparql_eval::SharedWorkspace<
            purrdf_sparql_eval::AdmittedOrderedMap<Iri, crate::OrderingStatus>,
        >,
    >,
    /// Best possible full-order position of an unreturned candidate.
    pub unemitted_order: Option<crate::OrderBound>,
    /// Explicit decimal units shared by all scores, even for an empty result.
    pub precision: Precision,
    /// Every producer's own status, keyed by its stratum.
    pub statuses: purrdf_sparql_eval::SharedWorkspace<
        purrdf_sparql_eval::AdmittedOrderedMap<Iri, ProducerStatus>,
    >,
    /// What each handed stream's index attested, keyed by its stratum: which
    /// generation answered, and whether that generation was whole.
    ///
    /// Read from [`RankedStream::attestation`] in
    /// [`FusionStream::new`](FusionStream::new), **before any row is pulled**.
    /// A generation is pinned when an index is opened, so the value read there
    /// is the truth for the whole read — asking at the end would ask a stream
    /// that a bounded fusion may have stopped, and the answer would depend on
    /// how deep the caller happened to read.
    ///
    /// # Both facts survive a bounded stop
    ///
    /// This is the load-bearing consequence of reading at construction. A
    /// stratum that attests [`ServiceLevel::Incomplete`] and is then stopped by
    /// the caller's [`TopK`](crate::TopK) appears **twice** in this trailer: as
    /// [`ProducerStatus::CeilingReached`] in [`Self::statuses`], and as
    /// `Incomplete` here. Had incompleteness been a terminal receipt instead,
    /// the bounded stop would have overwritten it — a stopped stream never
    /// returns a receipt at all — and the answer would have lost the hole in
    /// the index exactly in the runs where the bound made it matter.
    ///
    /// # The key set is a subset of [`Self::statuses`]'
    ///
    /// Only the streams this fusion was handed are keyed. A stratum that never
    /// became a stream — one whose unit failed to run, added afterwards through
    /// [`FusionTrailer::completed_with`] — has no attestation to name, because
    /// no index of its was ever opened. Its absence from this map is the honest
    /// answer, and it is deliberately not filled with
    /// [`PfAttestation::UNDECLARED`]: `Undeclared` means a producer was asked
    /// and said nothing, and fabricating it here would report a producer that
    /// was never asked as one that declined to answer.
    pub attestations: purrdf_sparql_eval::SharedWorkspace<
        purrdf_sparql_eval::AdmittedOrderedMap<Iri, PfAttestation>,
    >,
    /// What each handed stream declared about the rows it can name, keyed by its
    /// stratum: whether its search finds every row that was due, and whether a
    /// row it does name arrives at a rank no better than the one it earned.
    ///
    /// This is where a consumer learns that a stratum was served approximately,
    /// and it is where that producer's own words about the loss are read —
    /// verbatim, through [`RankFidelity::evidence`]. Nothing in this crate
    /// parses those strings or re-words them; the string the producer published
    /// is the string that arrives here.
    ///
    /// # It is read with [`Self::statuses`], never instead of it
    ///
    /// The two answer different questions under the same key, and only the pair
    /// is a complete answer. A status says **how the read ended**. A fidelity
    /// says **whether the rows that ended it were all the rows that were due**.
    /// So [`ProducerStatus::Exhausted`] beside a [`Completeness::Lossy`](crate::Completeness::Lossy)
    /// declaration is not a contradiction and not a completeness claim: it says
    /// the producer emitted every row its search produced, and the declaration
    /// beside it says the search does not produce every row there was.
    ///
    /// # Why it is pinned before the first row, like the attestations above
    ///
    /// Because a bounded read must not be able to destroy it. A stream a
    /// [`TopK`](crate::TopK) stopped never reports again, so a fidelity fetched
    /// at the end would go missing precisely in the runs where the caller read
    /// shallowly — which are the runs where an approximation matters most,
    /// because fewer rows were seen and more were left to be wrong about.
    ///
    /// # The key set
    ///
    /// Identical to [`Self::attestations`]' and [`Self::domains`]': every stream
    /// this fusion was handed, and nothing else. A stratum that never became a
    /// stream — one whose unit failed to run, added afterwards through
    /// [`FusionTrailer::completed_with`] — is **absent** rather than reported as
    /// [`RankFidelity::EXACT`], for the reason its attestation is absent: no
    /// producer was asked, and filling in the top of the lattice would report a
    /// producer that never answered as one that promised everything.
    pub fidelities: purrdf_sparql_eval::SharedWorkspace<
        purrdf_sparql_eval::AdmittedOrderedMap<Iri, RankFidelity>,
    >,
    /// Whether the fused scores are exact, or estimates whose error this answer
    /// bounds.
    ///
    /// [`ScoreExactness::Exact`] when every handed stream was complete and
    /// order-faithful, and [`ScoreExactness::Estimated`] naming exactly the
    /// strata that were not, on each side.
    ///
    /// # As of when
    ///
    /// Like every other field here it is as of the moment
    /// [`FusionStream::trailer`] was called, but unlike [`Self::statuses`] and
    /// [`Self::resolution`] it does not move between calls, and that difference
    /// is the point. Its inputs are [`Self::attestations`] and
    /// [`Self::fidelities`], both pinned before the first row was pulled; how
    /// deep a caller then read changes which streams are still open, never
    /// whether an index was whole or whether a producer's search was
    /// exhaustive. A caller that reads a trailer, certifies more rows and reads
    /// another gets a different set of statuses and the same exactness — which
    /// is exactly the invariance a read bound must not be able to destroy.
    pub exactness: ScoreExactness,
    /// The pinned plan the fused rows came from, when one is attached.
    pub plan_id: Option<PlanId>,
    /// The fusion profile in force.
    pub profile_id: crate::id::FusionProfileId,
    /// The evidence these rows were produced against: the content identity of
    /// [`Self::attestations`], which strata answered the exclusion lookups the
    /// rows were certified on, and the immutable caller-ordering semantics,
    /// snapshot and full-domain evidence when present.
    ///
    /// The third of the three identities an answer carries.
    /// [`Self::plan_id`] pins the question, [`Self::profile_id`] pins the law,
    /// and this pins the index generations that answered — so one equality
    /// comparison over the triple decides whether two answers are comparable at
    /// all. See [`EvidenceId`] for why the plan and the law are not enough on
    /// their own.
    ///
    /// # The exclusion lookups are evidence too
    ///
    /// A row certified on an `Excluded` verdict rests on that verdict as surely
    /// as on the rows beside it, so an answer whose certification leaned on a
    /// stratum's lookups is not the same evidence as one that read the stratum
    /// instead. The strata whose lookups this fusion asked — those
    /// [`Self::resolution`] records a nonzero
    /// [`StratumResolution::exclusion_lookups`] for — are therefore digested after
    /// the attestations. A stream [`execute`](crate::execute) produced admits a
    /// lookup only under the attestation its read pinned
    /// ([`ProtocolError::ExclusionAttestationMoved`]),
    /// and a caller's own [`RankedStream`] owes the same as surely as it owes its
    /// attestation, so naming the stratum binds its lookups to the generation
    /// already digested for it; an answer whose lookups were answered by another
    /// generation has no identity to replay, because it was refused.
    ///
    /// Without caller ordering, a fusion that asked no lookup digests exactly
    /// the attestation map, byte for byte the identity such a run always carried.
    /// The attestation half is immovable across repeated [`FusionStream::trailer`]
    /// calls; the lookup half
    /// moves only if the caller certifies further rows between two calls and the
    /// fusion asks a stratum it had not asked before — the evidence behind the
    /// answer grew, and the identity says so.
    ///
    /// Caller ordering additionally binds each stratum's immutable semantics
    /// IRI, snapshot and full-domain bound from [`Self::ordering`]. Its current
    /// [`OrderingStatus::unread`](crate::OrderingStatus::unread) bound remains
    /// visible there but is excluded from identity, preserving read-depth invariance.
    ///
    /// # Why [`Self::fidelities`] is deliberately NOT folded in
    ///
    /// The omission is a decision, not an oversight, and it follows the split
    /// this crate already draws between the two legs a producer fact travels on.
    /// An attestation is a fact about *this run* — which generation answered,
    /// whether that generation was whole — and it is exactly what this identity
    /// exists to pin, because two answers over two different index states must
    /// not share it.
    ///
    /// A fidelity is a *declaration*: a standing property of the producer, fixed
    /// when it was registered and identical on every invocation. It reaches
    /// identity through the other door —
    /// `RankedDeclaration::canonical_description` feeds the registry's content
    /// fingerprint, which feeds [`Self::plan_id`] — so a plan drawn from
    /// producers that approximate already differs from one drawn from producers
    /// that do not. Folding it here as well would pin one fact in two
    /// identities, and make an evidence digest move on something no run
    /// observed. [`Self::domains`], a declaration by the same reasoning, is
    /// absent for the same reason.
    pub evidence_id: EvidenceId,
    /// What each stream's rank resolution cost this fusion, keyed by stratum.
    ///
    /// Keyed by every stream this fusion was handed whose stratum the profile
    /// weights — *including* one that ended without emitting a row, which is
    /// reported with [`StratumResolution::ranks_pulled`] of zero. That is the
    /// more useful answer than omitting it: [`StratumResolution::separation`] is
    /// the resolution recorded for that stratum whether or not rows arrived, and
    /// the caller learns none arrived from the zero rather than from an absent
    /// key it would have to interpret.
    ///
    /// A stratum the profile declares no weight for is absent, because a profile
    /// silent about a stratum has said nothing about its resolution either. No
    /// such stream can have contributed anyway — the first row of one is refused
    /// as [`FusionError::UnknownStratum`](crate::FusionError::UnknownStratum),
    /// and [`fuse`](crate::fuse) refuses one before pulling at all — so this
    /// absence is reachable only by driving this type directly over a stream
    /// that had no rows to offer.
    ///
    /// The key set is a subset of [`Self::statuses`]', never the other way
    /// round. That map answers "what happened to this producer" and additionally
    /// names producers fusion never saw at all, which
    /// [`FusionTrailer::completed_with`] adds; this one answers "what did fusion
    /// read from this stream", and a producer that never became a stream was
    /// never read from.
    pub resolution: purrdf_sparql_eval::SharedWorkspace<
        purrdf_sparql_eval::AdmittedOrderedMap<Iri, StratumResolution>,
    >,
    /// The candidate-domain declaration each handed stream fused under, keyed
    /// by its stratum.
    ///
    /// Read from [`RankedStream::contract`] in
    /// [`FusionStream::new`](FusionStream::new), **before any row is pulled**,
    /// and reported verbatim. It is in the trailer because it is an input to
    /// the answer that the answer cannot otherwise be audited against: these
    /// declarations decide which streams fusion was allowed to skip when it
    /// certified a row, so a reader asking *why did this stratum stop at a
    /// bound instead of being read further* is asking about exactly this map.
    ///
    /// An answer whose every entry is
    /// [`CandidateDomains::Unrestricted`] was certified with no licence to skip
    /// anything, which is the strongest reading a fused row can have and is
    /// what every answer this engine produced before domains existed carried.
    /// An answer carrying a [`CandidateDomains::Within`] entry was certified
    /// partly on that producer's word, and the map is where a reader finds
    /// whose word it was.
    ///
    /// # The key set matches [`Self::attestations`]'
    ///
    /// Every stream this fusion was handed, and nothing else. A stratum that
    /// never became a stream — added afterwards by
    /// [`FusionTrailer::completed_with`] — declared nothing to this fusion
    /// because it was never read, and filling it with `Unrestricted` would
    /// report a producer that was never asked as one that promised to name
    /// anything.
    pub domains: purrdf_sparql_eval::SharedWorkspace<
        purrdf_sparql_eval::AdmittedOrderedMap<Iri, CandidateDomains>,
    >,
    /// What each handed stream declared its exclusion answers would be a fact
    /// about, keyed by its stratum.
    ///
    /// [`Self::domains`]' sibling, read from the same
    /// [`RankedStream::contract`] in [`FusionStream::new`] before any row is
    /// pulled, and in the trailer for the same reason: it is an input the answer
    /// cannot otherwise be audited against. A declaration and a lookup settle
    /// the *same* question — whether a stream that has not named a candidate
    /// ever will — and they settle it by different means, so a reader asking why
    /// a stratum stopped short needs to know which of the two was available to
    /// it.
    ///
    /// It is specifically what disambiguates an
    /// [`StratumResolution::exclusion_lookups`] of zero, which has two entirely
    /// different meanings. Under [`ExclusionBasis::Unavailable`] it is "nothing
    /// could be asked"; under a declared basis it is "nothing needed asking" —
    /// the frontier asks only about candidates a verdict could change the fate
    /// of. The count alone cannot tell those apart, and this map is where the
    /// difference is.
    ///
    /// The key set matches [`Self::domains`]' for the reason given there.
    pub exclusion_bases: purrdf_sparql_eval::SharedWorkspace<
        purrdf_sparql_eval::AdmittedOrderedMap<Iri, ExclusionBasis>,
    >,
    /// Whether the last row in the answer ties on score with a *settled* rival
    /// left outside it.
    ///
    /// `true` means the top-k boundary was decided by the tie-break's later keys
    /// — best stratum rank ascending, then canonical term bytes — rather than by
    /// relevance, so a different-but-equally-scoring candidate could have taken
    /// the final place. It is the consequence of coarse resolution a caller
    /// actually feels, and neither [`StratumResolution::separation`] nor
    /// [`StratumResolution::ranks_pulled`] can reveal it.
    ///
    /// # What `false` does and does not say
    ///
    /// The scan behind this flag counts only rivals that were already final when
    /// the last row was emitted, because only a final rival has a settled score
    /// to tie with — one that can still accumulate contributions is not yet tied
    /// with anything.
    ///
    /// So from `false` a caller may conclude exactly this: **no settled rival
    /// tied with the emitted row.** That covers the cases where the answer was
    /// not bounded by the top-k at all and where nothing was excluded, and it
    /// covers a cut that fell on a strict score difference.
    ///
    /// A caller may **not** conclude from `false` that the cut was decided on a
    /// strict score difference. A rival still live at that moment could have
    /// risen to exactly the emitted row's score had fusion read further; it is
    /// not counted here, and `false` is not evidence it does not exist. `false`
    /// is therefore not proof the final place was earned on relevance.
    ///
    /// There is a third class this flag cannot see at all, and it is not a live
    /// rival but an absent one. A stratum that declared
    /// [`Completeness::Lossy`](crate::Completeness::Lossy) may simply never have
    /// named a candidate that would have tied with — or beaten — the emitted
    /// row, and no amount of reading further would surface it, because not
    /// naming things is precisely what such a search does. Where
    /// [`Self::exactness`] is [`ScoreExactness::Estimated`], `false` is
    /// therefore silent about rivals that were never offered, as well as about
    /// rivals that were still live.
    ///
    /// This is what the field means, not a shortfall standing in for a stronger
    /// one. Settling every live rival would require pulling at least one row
    /// past the top-k, and how deep this fusion read is itself reported — as
    /// [`StratumResolution::ranks_pulled`], in this same trailer. Reading
    /// further to sharpen this field would falsify that one, so the flag is
    /// defined over what the bounded read had already settled.
    pub cut_on_a_tie: bool,
    /// The highest true score any candidate this fusion did **not** emit could
    /// have, or `None` where no finite such bound exists.
    ///
    /// It is the term that turns [`Self::certain_prefix`] from a statement about
    /// the rows in hand into a statement about membership. A row's own
    /// [`ScoreInterval`] bounds what the degraded strata could have done to *it*;
    /// this bounds what they could have done for a candidate the answer never
    /// names, which is the other half of "this row keeps its place".
    ///
    /// # Why it is on the trailer rather than recomputed from the rows
    ///
    /// Because it is not a function of the rows. Every term of it is a fact of
    /// the fusion that produced them — what each open stream was still offering
    /// when reading stopped, what the profile awards a rank-one row in each
    /// degraded stratum, and how far the candidates left in the frontier had
    /// already accumulated. None of that survives into a [`FusedRow`], and a
    /// holder of the rows alone could not derive it at any cost.
    ///
    /// # What it covers
    ///
    /// Two populations, and the bound is the larger of the two:
    ///
    /// * a candidate **no stream ever named** — bounded by the fusion's own
    ///   unseen-item threshold, plus the rank-one contribution of every degraded
    ///   stratum, since a stratum that could have missed a candidate entirely
    ///   could have missed it at rank one;
    /// * a candidate **named but never certified**, still in the frontier when
    ///   reading stopped — bounded by what it had already accumulated plus the
    ///   same per-candidate deficit [`FusedRow::interval`] reports for an
    ///   emitted row.
    ///
    /// # What it does NOT claim
    ///
    /// Nothing about *which* candidate that would be: knowing what a degraded
    /// stratum failed to name would mean knowing what it did not look at, which
    /// nobody has. It is a bound on a score and never a name.
    ///
    /// It speaks for the reads this trailer describes, not for reads that were
    /// never performed. A producer stopped at its plan depth, or one that could
    /// not run at all, states that shortfall in [`Self::statuses`] — the same
    /// division [`Self::exactness`] makes, and for the same reason: a shortfall
    /// a status already reports is not restated here as a number.
    ///
    /// `None` is the refusal [`ScoreInterval::Unbounded`] makes, in the same
    /// voice: where a stratum declared a perturbed order, an emitted rank bounds
    /// nothing, so no finite ceiling on an unemitted candidate exists and none is
    /// invented. The responsible strata are named in [`Self::exactness`].
    pub unemitted_ceiling: Option<Score>,
}

// Canonical discriminators for the evidence encoding. One tag space per enum,
// never reused, so a variant added to either enum takes the next free tag and
// leaves every identity already issued exactly where it was.
const GENERATION_UNDECLARED: u8 = 0;
const GENERATION_DECLARED: u8 = 1;
const SERVICE_UNDECLARED: u8 = 0;
const SERVICE_INCOMPLETE: u8 = 1;

/// Write `attestations` as the canonical bytes an [`EvidenceId`] digests.
///
/// One encoder, reached both by [`FusionTrailer::evidence_canonical_bytes`] and
/// by the fusion that mints the identity, so the bytes an answer's id was taken
/// over are the same bytes a holder of that answer can re-derive. Two encoders
/// agreeing today is a property that decays; one encoder is a property that
/// holds.
///
/// # The only canonical encoding of what the indexes attested
///
/// It is also the only one in the tree, and that is deliberate. The evaluator's
/// own per-relation ledger (`purrdf_sparql_eval::RelationWitness`) mints no bytes
/// of its own, so there is nothing here to agree with. The ledger could not be
/// the source of these bytes even if it did: it is keyed by RELATION IRI where
/// this is keyed by stratum, it holds sets where this holds the single generation
/// and service level a conforming unit's run collapses to (`sole_attestation` in
/// `crate::execute`), and it counts invocations — a quantity that follows the
/// evaluator's chunking of driving rows rather than anything an index said. An
/// evidence identity derived from that count would move between two runs over one
/// unchanged index, which is the exact opposite of what this identity is for.
///
/// # What the exclusion lookups add, and why a run without them is unchanged
///
/// A fused row can be certified on an exclusion verdict as well as on rows: a
/// lookup that answered `Excluded` stands in for rows the ranked read was never
/// taken far enough to name. That makes the lookups evidence the answer rests on,
/// so the strata whose lookups the fusion acted on — every key of `resolution`
/// with a nonzero [`StratumResolution::exclusion_lookups`] — are written after the
/// attestations, as their count and then each stratum in canonical order. What a
/// stratum's lookups attested needs no bytes of its own: a lookup is owed only
/// under the attestation its stream's read pinned, which is the entry already
/// written for that stratum above, and the executor refuses one answered under
/// any other before its verdict is read
/// ([`ProtocolError::ExclusionAttestationMoved`]).
/// So naming the stratum commits its lookups to exactly that attestation.
///
/// The section is written only when it is non-empty, which keeps every identity
/// minted for a run that asked no lookup byte for byte what it always was. The
/// encoding stays injective across the two shapes: the attestation section is
/// self-delimiting (its entry count comes first and every field is framed), so
/// the bytes either end there or go on with a lookup count of at least one.
///
/// The lookup *count* is deliberately absent, for the reason the invocation
/// count is absent from the attestations: how many lookups a fusion asked
/// follows how its frontier was scheduled, not what any index said.
#[cfg(test)]
pub(crate) fn evidence_canonical_bytes(
    attestations: &std::collections::BTreeMap<Iri, PfAttestation>,
    resolution: &std::collections::BTreeMap<Iri, StratumResolution>,
) -> Vec<u8> {
    let mut writer = Writer::new();
    write_evidence(&mut writer, || attestations.iter(), || resolution.iter());
    writer.into_bytes()
}

pub(crate) fn write_evidence<'a, B: crate::canonical::CanonicalSink, A, R>(
    writer: &mut Writer<B>,
    attestations: impl Fn() -> A,
    resolution: impl Fn() -> R,
) where
    A: ExactSizeIterator<Item = (&'a Iri, &'a PfAttestation)>,
    R: Iterator<Item = (&'a Iri, &'a StratumResolution)>,
{
    write_ordered_evidence(writer, attestations, resolution, None);
}

fn write_ordered_evidence<'a, B: crate::canonical::CanonicalSink, A, R>(
    writer: &mut Writer<B>,
    attestations: impl Fn() -> A,
    resolution: impl Fn() -> R,
    ordering: Option<&purrdf_sparql_eval::AdmittedOrderedMap<Iri, crate::OrderingStatus>>,
) where
    A: ExactSizeIterator<Item = (&'a Iri, &'a PfAttestation)>,
    R: Iterator<Item = (&'a Iri, &'a StratumResolution)>,
{
    writer.u16(if ordering.is_some() {
        EVIDENCE_VERSION + 1
    } else {
        EVIDENCE_VERSION
    });
    writer.u64(attestations().len() as u64);
    for (stratum, attestation) in attestations() {
        writer.string(stratum.as_str());
        match &attestation.generation {
            IndexGeneration::Undeclared => writer.u8(GENERATION_UNDECLARED),
            IndexGeneration::Declared(generation) => {
                writer.u8(GENERATION_DECLARED);
                writer.string(generation);
            }
        }
        match &attestation.service {
            ServiceLevel::Undeclared => writer.u8(SERVICE_UNDECLARED),
            ServiceLevel::Incomplete { reason } => {
                writer.u8(SERVICE_INCOMPLETE);
                // The host's verbatim reason is part of the identity rather
                // than decoration beside it: one generation read twice, once
                // missing a shard and once behind a lagging replica, is
                // different evidence and must not digest alike.
                writer.string(reason);
            }
        }
    }
    let looked_up = || {
        resolution()
            .filter(|(_, resolution)| resolution.exclusion_lookups > 0)
            .map(|(stratum, _)| stratum)
    };
    let strata = looked_up().count();
    if strata > 0 || ordering.is_some() {
        writer.u64(strata as u64);
        for stratum in looked_up() {
            writer.string(stratum.as_str());
        }
    }
    if let Some(ordering) = ordering {
        writer.u64(ordering.len() as u64);
        for (stratum, status) in ordering {
            writer.string(stratum.as_str());
            writer.string(status.evidence.semantics.as_str());
            writer.bytes(&status.evidence.snapshot);
            status.evidence.domain.write(writer);
        }
    }
}

impl FusionTrailer {
    /// The canonical bytes [`Self::evidence_id`] is the digest of.
    ///
    /// A pure function of [`Self::attestations`], which strata [`Self::resolution`]
    /// records exclusion lookups for, and the immutable caller-ordering semantics
    /// IRI, snapshot and full-domain bound in [`Self::ordering`] when present.
    /// The layout contains its version, the attestation entry count and every
    /// `(stratum, generation, service level)` in canonical stratum order. The
    /// lookup section names the strata asked; it is present when nonempty or when
    /// caller ordering follows. Caller ordering appends the count and each
    /// `(stratum, semantics, snapshot, domain)` in canonical stratum order.
    /// Mutable unread bounds are excluded: unchanged lookup strata and immutable
    /// ordering evidence produce identical bytes at any read depth.
    /// Sorting comes free from the admitted ordered map and is relied on, so no
    /// iteration order can reach the digest; each variable-length part is framed
    /// by its own length to keep the encoding injective, and little-endian integers
    /// make it identical on every target, `wasm32` included.
    ///
    /// Public because an identity nobody can re-derive is an identity nobody
    /// can audit. A caller holding a trailer can recompute
    /// [`EvidenceId::from_canonical`] over these bytes and confirm the id it
    /// was handed, or archive the bytes beside an answer so a later run can be
    /// compared against the evidence this one actually had — the same reason
    /// [`Plan::canonical_bytes`](crate::Plan::canonical_bytes) is public.
    ///
    /// # Errors
    /// Returns the original layout, admission or allocation refusal; a failed
    /// export never publishes a partial encoding.
    pub fn evidence_canonical_bytes(
        &self,
    ) -> Result<purrdf_sparql_eval::SharedWorkspace<purrdf_sparql_eval::AdmittedVec<u8>>, FusionError>
    {
        let mut writer = Writer::admitted(self.attestations.workspace());
        write_ordered_evidence(
            &mut writer,
            || self.attestations.iter(),
            || self.resolution.iter(),
            self.ordering.as_deref(),
        );
        writer.into_admitted().map_err(FusionError::from)
    }

    /// Add the status of every producer that never became a stream, and return
    /// the completed trailer.
    ///
    /// A fusion knows only the streams it was handed, and that is strictly fewer
    /// producers than a request reaches: a stratum whose unit failed to run has
    /// no stream to fuse, and one the profile declares no weight for is set
    /// aside before fusion sees it. Both are "an applicable producer that could
    /// not contribute", which §6 of the design record says the answer must carry
    /// alongside the ones that did — so the stage that *does* know them hands
    /// them here, rather than the answer reducing them to a count of strata that
    /// happened to fuse.
    ///
    /// A status this fusion verified is never replaced. Those were checked
    /// against the rows actually pulled ([`ProtocolError::ForgedReceipt`]), and
    /// an unverified report of the same stratum cannot be allowed to overwrite
    /// one that was; `statuses` fills only the strata the fusion never saw.
    ///
    /// Only [`Self::statuses`] grows. A producer that never became a stream
    /// gets no [`Self::attestations`] entry and does not change
    /// [`Self::evidence_id`], because no index of its was opened and there is
    /// nothing it attested — naming it `Undeclared` would report a producer
    /// that was never asked as one that answered with silence, and would make
    /// the evidence identity depend on a stratum that contributed no evidence.
    ///
    /// The result does not depend on `statuses`' iteration order: its keys are
    /// distinct and each is inserted only where nothing stands.
    ///
    /// This is a terminal operation on a terminal value — the trailer exists
    /// only after every stream reached its receipt — so nothing here makes a
    /// status readable mid-stream.
    ///
    /// # Errors
    /// Returns the original layout, admission or allocation refusal while
    /// constructing the complete immutable report. No partial report is returned.
    pub fn completed_with<I>(mut self, statuses: I) -> Result<Self, FusionError>
    where
        I: IntoIterator<Item = (Iri, ProducerStatus)>,
    {
        let workspace = self.statuses.workspace().clone();
        let mut completed = purrdf_sparql_eval::AdmittedOrderedMap::try_from_iter_admitted(
            self.statuses.iter().map(|(stratum, status)| {
                Ok((
                    stratum.clone_admitted(&workspace)?,
                    status.clone_admitted(&workspace)?,
                ))
            }),
            &workspace,
        )?;
        for (stratum, status) in statuses {
            if let ProducerStatus::CeilingReached { bound } = &status {
                bound.require_precision(self.precision)?;
            }
            if !completed.contains_key(&stratum) {
                completed.insert(
                    stratum.clone_admitted(&workspace)?,
                    status.clone_admitted(&workspace)?,
                )?;
            }
        }
        self.statuses = purrdf_sparql_eval::SharedWorkspace::new_admitted(completed, &workspace)?;
        Ok(self)
    }

    /// How many leading rows of `rows` are **certainly** in the answer.
    ///
    /// The longest prefix whose pessimistic positions beat every later row's
    /// optimistic position and the bound over candidates outside this answer.
    /// The built-in policy compares score floors and ceilings, admitting ties
    /// already settled by its total order. Caller ordering compares immutable
    /// leading keys, score intervals, caller tie keys and canonical terms; an
    /// unseen candidate has no known tie key, so equal leading key and score
    /// require a strict score advantage rather than a guessed tie-break.
    /// [`Self::unemitted_ceiling`] supplies the built-in score bound;
    /// [`Self::unemitted_order`] supplies the caller-key bound.
    ///
    /// # What this is for
    ///
    /// It is the answer to the question a consumer with a completeness
    /// obligation actually has. Told only that a stratum was approximate, its
    /// sole safe move is to downgrade the whole answer. Told which prefix is
    /// certain, it can present that prefix as settled and mark the rest — which
    /// is both more useful and more honest than either extreme.
    ///
    /// # Both terms are needed, and only one of them is about the rows
    ///
    /// The pairwise term settles the rows against each other. On its own it
    /// would settle nothing: a lossy stratum's whole failure mode is not naming
    /// things, so the candidate that displaces an emitted row is the one that is
    /// not in `rows` at all, and no comparison among the rows in hand can see
    /// it. [`Self::unemitted_ceiling`] is that missing term, and it is a fact of
    /// the fusion rather than of the rows — which is why it is carried on this
    /// trailer rather than recomputed here.
    ///
    /// A **degraded** stratum is charged its **rank-one** contribution there. A
    /// stratum that could have missed a candidate entirely could have missed it
    /// at rank one, and the profile's rank-one award is the supremum of what a
    /// row it never emitted could have been worth. The charge is therefore the
    /// largest one that stratum can justify, which is what makes the prefix
    /// under-claim rather than over-claim when the declarations are vague.
    ///
    /// # What it does NOT claim
    ///
    /// Membership, not order within a tie, and not exclusion past the prefix:
    ///
    /// * the built-in policy leaves exactly tied scores to best rank and
    ///   canonical term. Caller ordering uses its fixed tie key immediately
    ///   after score and the canonical term last. The last emitted row's tie
    ///   event is reported as [`Self::cut_on_a_tie`];
    /// * a row **past** the prefix is *possible*, never excluded. The prefix
    ///   ending at three says the first three keep their places, not that the
    ///   fourth has lost its own;
    /// * no candidate is named. Knowing *which* row a degraded stratum failed to
    ///   find would mean knowing what it did not look at, which nobody has. The
    ///   unemitted term bounds such a candidate's score without identifying it.
    ///
    /// It speaks for the reads this trailer describes. A producer stopped at its
    /// plan depth, or one that could not run at all, states that shortfall in
    /// [`Self::statuses`] rather than in any bound — the division
    /// [`Self::exactness`] already makes — so a consumer that needs the answer
    /// over reads that were never performed reads the statuses beside this
    /// number.
    ///
    /// # The degenerate cases, and why they are what they are
    ///
    /// * Every stratum exhaustive ([`ScoreExactness::Exact`]) ⇒ the prefix is
    ///   the whole of `rows`, which is the answer this engine always gave. Every
    ///   interval is zero-width, so the pairwise term is the emitted order
    ///   itself; and nothing outside `rows` can reach them either, because a row
    ///   is certified only over a threshold that bounds every candidate still to
    ///   come. The interval comparison derives the result for exact and
    ///   degraded answers alike; an exact label never bypasses validation.
    /// * Under the built-in policy, any [`ScoreInterval::Unbounded`] or absent
    ///   [`Self::unemitted_ceiling`] gives `0`: no score comparison can settle it.
    ///   A caller's strictly better leading key can still settle precedence
    ///   despite unbounded scores. An unbounded leading key cannot.
    /// * `rows` empty ⇒ `0`.
    ///
    /// # Why the comparison admits equality
    ///
    /// The built-in test is `floor(i) >= ceiling(j)`, not `>`, and the difference is not
    /// a rounding convenience — it is what keeps the common case from reading
    /// as uncertain. Two rows with the *same* score are ordinary: fixed-point
    /// reciprocal-rank decay quantizes adjacent ranks to one value routinely,
    /// and an exhaustive fusion with a tie in it has zero-width intervals on
    /// every row. Under a strict comparison that answer would report a certain
    /// prefix ending at the tie, claiming doubt where there is none.
    ///
    /// Equality is sound because the intervals still order the true scores:
    /// `true(i) >= floor(i) >= ceiling(j) >= true(j)`.
    ///
    /// # One backward pass
    ///
    /// "Beats every later row" is asked of every row, and asking it row by row
    /// would walk the suffix each time — quadratic in the answer, on the default
    /// path of every fused search. The suffix maximum of `ceiling` is carried
    /// backwards instead. Caller ordering carries a borrowed full-order bound
    /// over the same suffix. Both passes are linear in `rows` and acquire no
    /// term, key or container storage.
    ///
    /// `rows` is assumed to be in this fusion's emitted order, which is the
    /// order [`FusionStream::next`] yields and the order
    /// [`FusionResult`](crate::FusionResult) stores.
    /// # Errors
    /// Refuses scores or bounds in different precision from this trailer,
    /// unrepresentable interval endpoints (including inflation greater than the
    /// observed score), and malformed caller-key witnesses. Validation precedes
    /// uncertainty exits.
    pub fn certain_prefix(&self, rows: &[FusedRow]) -> Result<usize, FusionError> {
        if let Some(bound) = self.unemitted_ceiling {
            bound.require_precision(self.precision)?;
        }
        if let Some(bound) = &self.unemitted_order
            && let Some(score) = bound.score
        {
            score.require_precision(self.precision)?;
        }
        let ordering_semantics = self.ordering.as_ref().and_then(|sources| {
            sources
                .values()
                .next()
                .map(|source| &source.evidence.semantics)
        });
        if let Some(sources) = &self.ordering
            && sources
                .values()
                .any(|source| Some(&source.evidence.semantics) != ordering_semantics)
        {
            return Err(crate::OrderingError::PolicyMismatch {
                stratum: "certainty sources".to_owned(),
            }
            .into());
        }
        for row in rows {
            row.score.require_precision(self.precision)?;
            if let ScoreInterval::Bounded { inflation, deficit } = row.interval {
                row.score.checked_sub(inflation)?;
                row.score.checked_add(deficit)?;
            }
            if let Some(witness) = &row.order_witness {
                if ordering_semantics != Some(&witness.semantics) {
                    return Err(crate::OrderingError::PolicyMismatch {
                        stratum: "certainty witness".to_owned(),
                    }
                    .into());
                }
                if let Some(score) = witness.unseen.score {
                    score.require_precision(self.precision)?;
                }
            } else if self.ordering.is_some() {
                return Err(crate::OrderingError::MissingKey {
                    item: row.entity.as_str().to_owned(),
                }
                .into());
            }
        }
        if self.ordering.is_some() {
            return self.certain_order_prefix(rows);
        }
        // One unbounded row poisons the whole ranking: it could be worth
        // anything, so no row can be certain of outranking it.
        if rows
            .iter()
            .any(|row| matches!(row.interval, ScoreInterval::Unbounded { .. }))
        {
            return Ok(0);
        }
        // And an absentee nothing bounds poisons it the same way: `None` is the
        // identical refusal, made about the candidates this answer never named.
        let Some(unemitted) = self.unemitted_ceiling else {
            return Ok(0);
        };
        // The inflation term is a sum of contributions that are themselves
        // summands of `score`, so it cannot exceed it and this subtraction
        // cannot underflow. A failure means that a row was forged or the
        // contribution-subset invariant is broken; it must not become a
        // plausible numeric floor.
        let floor = |row: &FusedRow| match &row.interval {
            ScoreInterval::Bounded { inflation, .. } => row.score.checked_sub(*inflation),
            ScoreInterval::Unbounded { .. } => Ok(Score::zero(row.score.precision())),
        };
        let ceiling = |row: &FusedRow| match &row.interval {
            ScoreInterval::Bounded { deficit, .. } => row.score.checked_add(*deficit).ok(),
            ScoreInterval::Unbounded { .. } => None,
        };

        // Walked from the back so that "beats every later row" is a comparison
        // against one carried number. `suffix_ceiling` is the highest ceiling
        // strictly after the row being judged — `None` at the last row, whose
        // suffix is empty — and `suffix_unbounded` records a later row whose
        // ceiling overflowed, which no row can be proved to beat.
        let mut certain = rows.len();
        let mut suffix_ceiling: Option<Score> = None;
        let mut suffix_unbounded = false;
        for (position, row) in rows.iter().enumerate().rev() {
            let mine = floor(row)?;
            let settled = !suffix_unbounded
                && suffix_ceiling.is_none_or(|rival| mine >= rival)
                && mine >= unemitted;
            if !settled {
                // Going backwards, every write is to a smaller position than the
                // last, so the final write is the EARLIEST unsettled row — and
                // the prefix is exactly what lies before it.
                certain = position;
            }
            match ceiling(row) {
                Some(reach) => {
                    if suffix_ceiling.is_none_or(|best| reach > best) {
                        suffix_ceiling = Some(reach);
                    }
                }
                None => suffix_unbounded = true,
            }
        }
        Ok(certain)
    }

    fn certain_order_prefix(&self, rows: &[FusedRow]) -> Result<usize, FusionError> {
        let mut suffix = self
            .unemitted_order
            .as_ref()
            .ok_or_else(|| crate::OrderingError::Uncertified {
                reason: "caller-key trailer has no full-order remainder bound".to_owned(),
            })?
            .view();
        let mut certain = rows.len();
        for (position, row) in rows.iter().enumerate().rev() {
            let witness =
                row.order_witness
                    .as_ref()
                    .ok_or_else(|| crate::OrderingError::MissingKey {
                        item: row.entity.as_str().to_owned(),
                    })?;
            let (floor, ceiling) = match row.interval {
                ScoreInterval::Bounded { inflation, deficit } => (
                    row.score.checked_sub(inflation)?,
                    Some(row.score.checked_add(deficit)?),
                ),
                ScoreInterval::Unbounded { .. } => (Score::zero(self.precision), None),
            };
            if !suffix.is_after(&witness.keys, floor, &row.entity)? {
                certain = position;
            }
            suffix = suffix.union(crate::ordering::OrderBoundView::known(
                &witness.keys,
                ceiling,
                &row.entity,
            ));
        }
        Ok(certain)
    }
}

/// The current head of one stream, already validated and contribution-checked.
#[derive(Clone, Debug)]
struct Head {
    keys: Option<purrdf_sparql_eval::SharedWorkspace<crate::CandidateKeys>>,
    rank: u64,
    contribution: RawScore,
    item: Term,
    /// The block the producer said this row was drawn from, already measured
    /// against the stream's own declaration in [`FusionStream::fetch`].
    ///
    /// Carried on the head rather than checked and dropped there, because the
    /// claim it makes is about the **candidate** and the candidate is not known
    /// to collide with anything until [`FusionStream::pull`] looks it up. Two
    /// streams that place one candidate in two blocks is the fact that falsifies
    /// the axiom the threshold rests on, and it cannot be seen one row at a time.
    block: RowBlock,
}

/// The block a candidate has been placed in, and the stream that placed it
/// there.
///
/// Held per candidate rather than per stream, because a stream declared over
/// several blocks names a different one on different rows: there is no
/// per-stream answer to read this off. The stream index travels with the tag
/// because it is half of what [`ProtocolError::CandidateInTwoBlocks`] reports —
/// a reader that learns a candidate was placed in two blocks and not which two
/// producers did it has nothing to go and fix.
///
/// `Option<BlockWitness>` is this crate's ordinary "not recorded yet", not a
/// defaulted [`RowBlock`]: the absence here means *no row has named a block for
/// this candidate*, which is a fact about the engine's own state rather than a
/// producer's declaration. The producer-facing absence stays
/// [`RowBlock::Undeclared`], where it is a first-class value precisely so it
/// cannot be unwrapped into one.
///
/// # Why it is held behind a `Box`
///
/// A [`DomainTag`] carries a parsed IRI — its text and the byte ranges of five
/// components — so it is well over a hundred bytes wide, and the value it lives
/// in is the one structure whose size the frontier argument is about. Inline, it
/// would be charged to **every** frontier candidate, including every candidate of
/// a fusion where no stream declared anything at all: the measured peak of the
/// unrestricted fixtures in `fusion_frontier_alloc` rose by tens of kilobytes on
/// exactly that. Behind a `Box` the unplaced candidate pays one pointer and the
/// placed one pays a single small allocation, so the cost follows the rows that
/// actually named a block rather than the frontier's width.
#[derive(Clone, Debug)]
struct BlockWitness {
    /// The stream that first named a block for the candidate, indexed exactly as
    /// `heads` and `domains` are.
    stream: usize,
    /// The block it named.
    block: DomainTag,
}

/// A candidate's accumulated NRA state.
#[derive(Debug)]
struct CandidateState {
    keys: Option<purrdf_sparql_eval::SharedWorkspace<crate::CandidateKeys>>,
    lower_bound: RawScore,
    contributions: purrdf_sparql_eval::AdmittedVec<(Iri, u64, RawScore)>,
    /// The streams that have named this candidate.
    ///
    /// It answers two questions, and the second is why no separate field holds
    /// `Dom(x)`. It is the membership half of [`FusionStream::is_final`]; and
    /// it *is* `Dom(x)` — the set of blocks this candidate can lie in is
    /// exactly the intersection of the declared domains of the streams in here,
    /// so storing that intersection would be storing a pure function of a set
    /// the engine already holds. Derived on demand by
    /// [`FusionStream::could_name`], which costs a scan over a handful of tags
    /// and no allocation at all; a stored copy would cost one heap-allocated
    /// tag set **per candidate**, in the one structure whose size the frontier
    /// argument is about.
    seen_streams: AdmittedOrderedSet<usize>,
    /// The block this candidate has been placed in, and by which stream, once
    /// some row has named one.
    ///
    /// It is the axiom's per-candidate witness: every later row naming this
    /// candidate is measured against it, and a row naming a different block is
    /// refused as [`ProtocolError::CandidateInTwoBlocks`]. A candidate no row
    /// has placed holds `None` and constrains nothing, which is the honest state
    /// for a candidate only unrestricted streams have named.
    ///
    /// # What it costs, and why it is not derived instead
    ///
    /// One pointer per frontier candidate, and one small allocation for each
    /// candidate a row actually placed — the first placement only; later rows
    /// compare and write nothing. A candidate no row placed, which is every
    /// candidate of a fusion that declares nothing, pays the pointer and no heap
    /// at all. It cannot be derived from `seen_streams` the way `Dom(x)` is: `Dom(x)` is a function of
    /// the *declarations*, which the engine already holds, whereas this is a
    /// function of the **rows**, which are gone as soon as they are merged. A
    /// stream declared over several blocks names a different one on different
    /// rows, so there is nothing per-stream to recompute it from.
    block: Option<Box<BlockWitness>>,
    /// The streams this fusion has **asked** about this candidate, whatever they
    /// answered.
    ///
    /// The budget's memory. A producer's answer about one candidate is a
    /// standing fact — its term universe does not change while its own rows are
    /// being read — so asking twice would be paying twice for one answer, and
    /// the same frontier candidate is a candidate for a lookup on every pass.
    /// With this, each (candidate, stream) pair costs at most one lookup for the
    /// whole read; without it the cost is that pair times the number of passes,
    /// which is quadratic in exactly the configuration the mechanism exists to
    /// make cheap. It is also what retires the pair from selection's own
    /// bookkeeping: a stream asked about a candidate leaves that candidate's
    /// `pending` set ([`Signature`]), so a pass never reads it again.
    ///
    /// A superset of [`Self::excluded`] rather than a partition with it: the
    /// answer and the fact that an answer was received are different questions,
    /// and the second is what stops a second ask.
    asked: AdmittedOrderedSet<usize>,
    /// The streams observed to exclude this candidate.
    ///
    /// The *observational* half of [`FusionStream::may_still_name`], beside the
    /// declarative half [`FusionStream::could_name`] derives from the domains.
    /// A stream in here has said, about this one candidate, that it will never
    /// name it — which no declaration about blocks could say, and which is the
    /// only evidence that settles finality where two producers declare the same
    /// block and their results do not overlap.
    ///
    /// It is kept as evidence and not merely as a licence: a stream that names a
    /// candidate it excluded is refused by name
    /// ([`ProtocolError::ExclusionContradicted`]), and that refusal needs the
    /// observation the certification was taken under.
    ///
    /// # What both sets cost, and when
    ///
    /// No arena storage, for a fusion no producer declared a basis in: the
    /// empty admitted sets acquire storage only on insertion, and nothing
    /// inserts where no stream is ever asked. Their inline owners retain the
    /// original authority; every actual arena growth is admitted before birth.
    excluded: AdmittedOrderedSet<usize>,
}

impl CandidateState {
    /// A candidate that has been named by some stream but has accumulated
    /// nothing yet.
    ///
    /// A zero lower bound is the honest starting point rather than a placeholder:
    /// before any contribution is summed, zero is exactly what this candidate is
    /// known to score.
    fn new(workspace: &purrdf_sparql_eval::WorkspaceCapability) -> Self {
        Self {
            keys: None,
            lower_bound: RawScore::ZERO,
            contributions: purrdf_sparql_eval::AdmittedVec::new(workspace),
            seen_streams: AdmittedOrderedSet::new(workspace),
            block: None,
            asked: AdmittedOrderedSet::new(workspace),
            excluded: AdmittedOrderedSet::new(workspace),
        }
    }

    /// The best (minimum) rank this candidate holds in any stratum.
    fn best_rank(&self) -> u64 {
        self.contributions
            .iter()
            .map(|(_, rank, _)| *rank)
            .min()
            .unwrap_or(u64::MAX)
    }
}

/// A set of stream indexes, held as a bitset so a signature is compared and
/// ordered without allocating.
///
/// Every set one fusion builds has the same width — the number of streams it
/// was handed — so every set one fusion builds is the same variant, and the
/// derived order is a total order over them. Sixty-four streams or fewer, which
/// is every fusion a profile of distinct strata describes in practice, fit one
/// word inline; a wider fusion pays one small allocation per set and is ordered
/// word by word, which is still a fixed order independent of any hashing.
#[derive(Debug)]
enum StreamSet {
    /// At most sixty-four streams: bit `i` is stream `i`.
    Narrow(u64),
    /// More than sixty-four: word `i / 64`, bit `i % 64`.
    Wide(purrdf_sparql_eval::AdmittedVec<u64>),
}

impl StreamSet {
    /// The empty set over `width` streams.
    fn empty(
        width: usize,
        workspace: &purrdf_sparql_eval::WorkspaceCapability,
    ) -> Result<Self, FusionError> {
        if width <= 64 {
            Ok(Self::Narrow(0))
        } else {
            let count = width.div_ceil(64);
            let mut words = purrdf_sparql_eval::AdmittedVec::with_capacity(count, workspace)?;
            for _ in 0..count {
                words.push(0)?;
            }
            Ok(Self::Wide(words))
        }
    }

    fn insert(&mut self, index: usize) {
        match self {
            Self::Narrow(word) => *word |= 1 << index,
            Self::Wide(words) => words.as_mut_slice()[index / 64] |= 1 << (index % 64),
        }
    }

    fn contains(&self, index: usize) -> bool {
        match self {
            Self::Narrow(word) => word & (1 << index) != 0,
            Self::Wide(words) => words[index / 64] & (1 << (index % 64)) != 0,
        }
    }

    /// Whether the two sets share a stream. Both are built over one fusion's
    /// width, so a mixed pair never arises; it is answered `false` rather than
    /// by a panic, because a disjointness claim about sets that share nothing
    /// by construction is the true one.
    fn intersects(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Narrow(left), Self::Narrow(right)) => left & right != 0,
            (Self::Wide(left), Self::Wide(right)) => {
                left.iter().zip(right.iter()).any(|(l, r)| l & r != 0)
            }
            _ => false,
        }
    }
}

impl PartialEq for StreamSet {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}
impl Eq for StreamSet {}
impl PartialOrd for StreamSet {
    fn partial_cmp(&self, other: &Self) -> Option<core::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for StreamSet {
    fn cmp(&self, other: &Self) -> core::cmp::Ordering {
        match (self, other) {
            (Self::Narrow(left), Self::Narrow(right)) => left.cmp(right),
            (Self::Wide(left), Self::Wide(right)) => left.iter().cmp(right.iter()),
            (Self::Narrow(_), Self::Wide(_)) => core::cmp::Ordering::Less,
            (Self::Wide(_), Self::Narrow(_)) => core::cmp::Ordering::Greater,
        }
    }
}

/// Which streams a frontier candidate is still waiting on, as a pure function
/// of its own state and the declarations — the key [`SelectionIndex`] groups
/// candidates under.
///
/// Neither half mentions whether a stream is still open. That is deliberate:
/// streams close for every candidate at once, and a key that moved when they did
/// would have to re-file the whole frontier. Open-ness is instead intersected
/// in at the moment a question is asked, once per group rather than once per
/// candidate.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Signature {
    /// The streams that have not named this candidate and are still licensed
    /// to ([`FusionStream::may_still_name`]).
    ///
    /// Intersected with the open streams it is exactly what
    /// [`FusionStream::is_final`] and [`FusionStream::upper_bound`] range over:
    /// a candidate is final when the intersection is empty, and `U(x)` is
    /// `L(x)` plus the heads of the streams in it.
    reach: StreamSet,
    /// The streams in `reach` that declared an exclusion basis and have not yet
    /// been asked about this candidate — the pairs
    /// [`FusionStream::observe_exclusions`] may still pay a lookup for.
    pending: StreamSet,
}

/// A frontier candidate's place in the declared emission order: score
/// descending, then best rank ascending, then canonical term bytes ascending.
///
/// The order is [`FusionStream::is_better`], spelled as an [`Ord`] so an
/// ordered set can hold it. It is total because the term is unique within the
/// frontier.
#[derive(Clone, Debug)]
struct RankKey {
    keys: Option<purrdf_sparql_eval::SharedWorkspace<crate::CandidateKeys>>,
    score: RawScore,
    best_rank: u64,
    id: CandidateId,
}

/// A [`RankKey`] read through borrowed parts, so a key can be found in — and
/// taken out of — an ordered set without cloning the term it carries.
trait RankOrder {
    fn keys(&self) -> Option<&crate::CandidateKeys>;
    fn score(&self) -> RawScore;
    fn best_rank(&self) -> u64;
    fn term(&self) -> &str;
}

/// The one comparison both [`RankKey`] and its borrowed probe are ordered by,
/// so the set's order and the lookup's order cannot drift apart.
fn rank_order(left: &dyn RankOrder, right: &dyn RankOrder) -> core::cmp::Ordering {
    left.keys()
        .map(|keys| keys.leading.as_slice())
        .cmp(&right.keys().map(|keys| keys.leading.as_slice()))
        .then_with(|| right.score().cmp(&left.score()))
        .then_with(|| match (left.keys(), right.keys()) {
            (Some(left), Some(right)) => left.tie.as_slice().cmp(right.tie.as_slice()),
            _ => left.best_rank().cmp(&right.best_rank()),
        })
        .then_with(|| left.term().cmp(right.term()))
}

impl RankOrder for RankKey {
    fn keys(&self) -> Option<&crate::CandidateKeys> {
        self.keys.as_deref()
    }
    fn score(&self) -> RawScore {
        self.score
    }
    fn best_rank(&self) -> u64 {
        self.best_rank
    }
    fn term(&self) -> &str {
        self.id.as_str()
    }
}

/// A lookup key for a [`RankKey`], borrowing the term rather than owning it.
struct RankProbe<'a> {
    keys: Option<&'a crate::CandidateKeys>,
    score: RawScore,
    best_rank: u64,
    term: &'a str,
}

impl RankOrder for RankProbe<'_> {
    fn keys(&self) -> Option<&crate::CandidateKeys> {
        self.keys
    }
    fn score(&self) -> RawScore {
        self.score
    }
    fn best_rank(&self) -> u64 {
        self.best_rank
    }
    fn term(&self) -> &str {
        self.term
    }
}

impl PartialEq for RankKey {
    fn eq(&self, other: &Self) -> bool {
        rank_order(self, other).is_eq()
    }
}

impl Eq for RankKey {}

impl PartialOrd for RankKey {
    fn partial_cmp(&self, other: &Self) -> Option<core::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for RankKey {
    fn cmp(&self, other: &Self) -> core::cmp::Ordering {
        rank_order(self, other)
    }
}

impl<'a> Borrow<dyn RankOrder + 'a> for RankKey {
    fn borrow(&self) -> &(dyn RankOrder + 'a) {
        self
    }
}

impl PartialEq for dyn RankOrder + '_ {
    fn eq(&self, other: &Self) -> bool {
        rank_order(self, other).is_eq()
    }
}

impl Eq for dyn RankOrder + '_ {}

impl PartialOrd for dyn RankOrder + '_ {
    fn partial_cmp(&self, other: &Self) -> Option<core::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for dyn RankOrder + '_ {
    fn cmp(&self, other: &Self) -> core::cmp::Ordering {
        rank_order(self, other)
    }
}

/// The frontier again, filed so selection never walks it.
///
/// Every frontier candidate appears here exactly once, under its current
/// [`Signature`] and in [`RankKey`] order within it. Written at the three places
/// a candidate's state changes — [`FusionStream::pull`] (a contribution and a
/// namer), [`FusionStream::observe_exclusions`] (an answer) and
/// [`FusionStream::next`] (an emission) — and nowhere else.
///
/// # Why grouping by signature is enough
///
/// Two questions are asked of the frontier on every pass of the row loop, and
/// both are about extremes. *Which final candidate comes first?* — final is a
/// signature whose `reach` meets no open stream, and within one group the first
/// key is the best. *How high can any unfinished candidate still climb?* — every
/// member of one group adds the heads of the same streams to its score, so the
/// group's best score bounds all of them. Each pass therefore reads one key per
/// group instead of one state per candidate, and the heads moving on every pull
/// moves no key at all.
///
/// # What it costs
///
/// One [`RankKey`] per frontier candidate — its score, its best rank and a copy
/// of its term — plus one signature per distinct group. The term is cloned once,
/// when the candidate enters the frontier, and is moved rather than cloned on
/// every later re-filing. The number of groups is bounded by the number of
/// distinct (`reach`, `pending`) pairs, which is at most the frontier's size and
/// at most `3^streams`, and is a handful for every fixture this crate carries.
#[derive(Debug)]
struct SelectionIndex {
    groups: purrdf_sparql_eval::AdmittedOrderedMap<
        Signature,
        purrdf_sparql_eval::AdmittedOrderedMap<RankKey, ()>,
    >,
}

impl SelectionIndex {
    fn new(workspace: &purrdf_sparql_eval::WorkspaceCapability) -> Self {
        Self {
            groups: purrdf_sparql_eval::AdmittedOrderedMap::new(workspace),
        }
    }

    fn insert(&mut self, signature: Signature, key: RankKey) -> Result<(), FusionError> {
        if let Some(members) = self.groups.get_mut(&signature) {
            members.insert(key, ())?;
        } else {
            let mut members = purrdf_sparql_eval::AdmittedOrderedMap::new(self.groups.workspace());
            members.insert(key, ())?;
            self.groups.insert(signature, members)?;
        }
        Ok(())
    }

    /// Take the key `probe` names out of the `signature` group, dropping the
    /// group once it is empty so a pass never visits a group with no members.
    fn take(&mut self, signature: &Signature, probe: &RankProbe<'_>) -> Option<RankKey> {
        let members = self.groups.get_mut(signature)?;
        let (key, ()) = members.remove_entry(probe as &dyn RankOrder)?;
        if members.is_empty() {
            self.groups.remove(signature);
        }
        Some(key)
    }
}

/// What survives a candidate's certification, so the answer invariant can
/// outlive the frontier.
///
/// Deliberately not a second `CandidateState`. Once a row is emitted its score
/// is settled and its provenance has been handed to the caller, so the only
/// question anyone can still ask about it is the one this answers: *which
/// streams already named it*. Keeping anything more would be keeping a copy of
/// the answer, which is the caller's to hold and not this engine's.
#[derive(Debug)]
struct EmittedRecord {
    keys: Option<purrdf_sparql_eval::SharedWorkspace<crate::CandidateKeys>>,
    /// The stream indexes that contributed to the candidate before it
    /// certified — [`CandidateState::seen_streams`], moved out of the state
    /// being dropped rather than rebuilt.
    ///
    /// It carries the candidate's `Dom(x)` with it, at no extra cost: the
    /// blocks a certified candidate could lie in are the intersection of the
    /// declarations of exactly these streams, so a stream naming it *after* it
    /// certified is held to the same declaration a stream naming it before
    /// would have been. Without that, the domain promise would hold only while
    /// a candidate sat in the frontier — which is to say it would hold or not
    /// depending on how deep the caller happened to read, the identical failure
    /// the [`DuplicatePolicy::Unique`] promise is kept past the frontier to
    /// avoid.
    named_by: AdmittedOrderedSet<usize>,
    /// The block the candidate was placed in before it certified, moved out of
    /// the state being dropped rather than rebuilt.
    ///
    /// It is kept past the frontier for exactly the reason `named_by` is. A
    /// candidate's placement is a fact about the candidate, so a stream naming it
    /// *after* it certified is measured against the same placement a stream
    /// naming it before would have been — otherwise the axiom would hold or not
    /// depending on how deep the caller happened to read, which is no invariant
    /// at all.
    block: Option<Box<BlockWitness>>,
    /// The streams that excluded the candidate before it certified —
    /// [`CandidateState::excluded`], moved out of the state being dropped rather
    /// than rebuilt.
    ///
    /// Kept past the frontier for the reason `named_by` and `block` are, and the
    /// reason is sharper here because certification may have **rested** on it: a
    /// candidate is final when every open stream has either named it or cannot,
    /// and an exclusion is one of the two ways a stream cannot. So a stream that
    /// names this candidate afterwards has contradicted the very observation the
    /// certification was taken under, and without this the engine would have no
    /// record of that observation and would report the row as an invariant
    /// violation of its own ([`FusionError::MalformedProfile`]) — blaming the
    /// engine for a producer's self-contradiction, and naming no witness.
    excluded: AdmittedOrderedSet<usize>,
}

/// Certified-candidate membership over the shared admitted fixed-hash table.
/// Its iteration order is unobserved: this wrapper exposes only recording and
/// lookup. Ordered selection uses the ordered arena, while this lookup pays
/// fixed-hash cost and retains its original native capacity and payload owners.
#[derive(Debug, Default)]
struct EmittedTable {
    /// The certified candidates, keyed by canonical term. Private with no
    /// escape hatch: see this type's own docs for why that is the point.
    entries: AdmittedMap<Term, EmittedRecord>,
}

impl EmittedTable {
    /// Record that `item` has certified, under the record its frontier state
    /// left behind.
    ///
    /// The displaced value, if any, is dropped rather than returned: a candidate
    /// leaves the frontier exactly once, so a second insertion under one key
    /// cannot happen, and returning a value no caller may read would only
    /// invite one to start reading it.
    fn record(
        &mut self,
        item: Term,
        record: EmittedRecord,
        workspace: &purrdf_sparql_eval::WorkspaceCapability,
    ) -> Result<(), FusionError> {
        self.entries.insert_admitted(item, record, workspace)?;
        Ok(())
    }

    /// What `item` carried when it certified, or `None` if it never has.
    fn get(&self, item: &Term) -> Option<&EmittedRecord> {
        self.entries.get(item)
    }
}

/// What a fusion holding at least one degraded stream needs on its row loop,
/// derived once before a row is pulled.
///
/// Every field is a pure function of facts [`FusionStream::new`] has already
/// pinned — the producers' declarations, their indices' attestations, and the
/// profile — and none of them can move once reading starts. They are held
/// because [`FusionStream::score_interval`] asks all three **per emitted row**:
/// re-deriving them there recomputed a `BTreeMap` lookup, a fixed-point
/// division and a linear scan over the streams, once per contribution, for
/// answers that were settled before row one.
struct Degradation {
    /// Whether each stream may have failed to name a row that was due: it
    /// declared a lossy search, or the index behind it attested it was short.
    ///
    /// Indexed by stream, like `heads` and `domains`, because that is how it is
    /// asked. At least one entry is `true` — a fusion with none holds no
    /// [`Degradation`] at all.
    degraded: purrdf_sparql_eval::AdmittedVec<bool>,
    /// Whether the index behind each stream attested it was short
    /// ([`ServiceLevel::Incomplete`]) — the half of `degraded` an exclusion
    /// lookup cannot discharge.
    ///
    /// Held apart from `degraded` because the two halves answer an `Excluded`
    /// differently. A lossy *search* over a whole index misses rows the index
    /// holds, so the index's own "I hold no entry for it" settles what the
    /// search could have missed for that candidate. A *short index* misses
    /// documents it does not hold, and "I hold no entry for it" is exactly the
    /// statement those documents make — so it settles nothing about them. See
    /// [`FusionStream::score_interval`].
    short: purrdf_sparql_eval::AdmittedVec<bool>,
    /// The contribution each stream would award a rank-one row, or `None` where
    /// the profile's arithmetic refused to produce one.
    ///
    /// `None` is **not** a value and is never read as one. It records only that
    /// the precomputation refused; the refusal itself is deliberately not
    /// stored. A [`FusionError`] is not `Clone`, and a cached one would in any
    /// case be a refusal raised at construction rather than at the call that
    /// asked — so [`FusionStream::rank_one_contribution`] re-derives on that
    /// arm, and a caller sees the same error, from the same operands, at the
    /// same point in the read as it always has.
    rank_one: purrdf_sparql_eval::AdmittedVec<Option<RawScore>>,
    /// The stream index serving each stratum.
    ///
    /// First entry wins, exactly as the linear scan it replaces did: a caller
    /// driving [`FusionStream`] directly may hand it two streams tagged with one
    /// stratum, and no answer may move because a lookup changed shape.
    stratum_index: purrdf_sparql_eval::AdmittedOrderedMap<Iri, usize>,
}

impl Degradation {
    /// The stream index serving `stratum`, if this fusion was handed one.
    fn index_of(&self, stratum: &Iri) -> Option<usize> {
        self.stratum_index.get(stratum).copied()
    }
}

/// The NRA fusion engine over a set of verified ranked streams.
///
/// `FusionStream` is generic over the stream type and produces [`FusedRow`]s on
/// demand. Call [`next`](FusionStream::next) until it returns `Ok(None)`, then
/// [`trailer`](FusionStream::trailer) for the producers' statuses.
pub struct FusionStream<'p, S: RankedStream> {
    empty_order_key: Option<crate::OrderBytes>,
    terminal_ordering_failure: Option<Box<crate::OrderingError>>,
    ordering: Option<purrdf_sparql_eval::AdmittedVec<crate::OrderingStatus>>,
    workspace: purrdf_sparql_eval::WorkspaceCapability,
    // A refused mutation cannot be resumed or reported as successful. Retain
    // the first native cause without rendering or acquiring another buffer.
    terminal_failure: Option<purrdf_sparql_eval::EvalError>,
    // Constructed only for explicitly scoped composition. Ordinary fusion pays
    // no dictionary, row observation or native metadata arena allocation.
    scoped: Option<ScopedFusion>,
    streams: purrdf_sparql_eval::AdmittedVec<(Iri, S)>,
    profile: purrdf_core::ownership::OwnedOrBorrowed<'p, FusionProfile>,
    plan_id: Option<PlanId>,
    initialized: bool,
    heads: purrdf_sparql_eval::AdmittedVec<Option<Head>>,
    exhausted: purrdf_sparql_eval::AdmittedVec<bool>,
    last_ranks: purrdf_sparql_eval::AdmittedVec<u64>,
    rank_laws: purrdf_sparql_eval::AdmittedVec<purrdf_sparql_eval::RankLaw>,
    shared_ranks_observed: purrdf_sparql_eval::AdmittedVec<u64>,
    rows_pulled: purrdf_sparql_eval::AdmittedVec<u64>,
    last_contribution: purrdf_sparql_eval::AdmittedVec<Option<RawScore>>,
    /// Per-stream count of adjacent ranks whose contributions were equal.
    ///
    /// Counted by [`Self::count_collision`] against the previous row's
    /// contribution, one equality compare per row. It is the exact number of
    /// ranks this run could not separate — an observation, not the profile's
    /// a-priori bound.
    collisions_observed: purrdf_sparql_eval::AdmittedVec<u64>,
    /// What every handed stream declared its exclusion answers would be a fact
    /// about, read in [`Self::new`] before a single row was pulled.
    ///
    /// Held per stream for the reason `domains` is: the question *may I ask this
    /// stream about a candidate* is shaped per stream and asked on every pass of
    /// the row loop. Read once, because a basis is a standing declaration — true
    /// from registration, unchanged by how deep this fusion reads — and asking
    /// again later would be asking a stream a bounded stop may have left in a
    /// state with nothing to say.
    exclusion_bases: purrdf_sparql_eval::AdmittedVec<ExclusionBasis>,
    /// Whether **any** stream declared a basis at all.
    ///
    /// The whole cost of this mechanism to a fusion that does not use it: one
    /// bool test per pass of the row loop, and no frontier walk. Derived in
    /// [`Self::new`] from `exclusion_bases`, which cannot change, rather than
    /// re-scanned per pass — the same precomputation the degradation table makes,
    /// for the same reason.
    exclusion_declared: bool,
    /// Per-stream count of exclusion lookups this fusion actually made.
    ///
    /// Reported by the trailer as
    /// [`StratumResolution::exclusion_lookups`]. Counted here, by the engine
    /// that asked, rather than read back off a producer: a producer's own count
    /// would measure whatever that producer chose to count, and this number's
    /// whole use is comparing what the engine spent against the read it saved.
    exclusion_lookups: purrdf_sparql_eval::AdmittedVec<u64>,
    /// What each handed stream's read attested before its first row, held per
    /// stream so its settlement is measured against the announcement it made
    /// rather than against whatever another stream of the same stratum said.
    ///
    /// The same values [`Self::attestations`] reports by stratum, read in the
    /// same one pass over the streams.
    announced: purrdf_sparql_eval::AdmittedVec<PfAttestation>,
    /// The identity set of every stream that declared
    /// [`DuplicatePolicy::Allowed`], and `None` for every stream that declared
    /// [`DuplicatePolicy::Unique`].
    ///
    /// The absence is the point, not a micro-optimization: this is the only
    /// structure in the engine that grows with the rows pulled, and a stream
    /// that promised no repeats has nothing for it to hold. `None` also makes
    /// the promise structural — there is no set for a later edit to start
    /// filling on a stream that declined to pay for one.
    seen_items: purrdf_sparql_eval::AdmittedVec<Option<AdmittedOrderedSet<Term>>>,
    /// What every handed stream declared about the blocks of the candidate
    /// universe it may name, read in [`Self::new`] before a single row was
    /// pulled, and held for the whole fusion.
    ///
    /// Indexed by stream, exactly as `heads` and `seen_items` are, because that
    /// is how every question asked of it is shaped: *can stream `s` still name
    /// this candidate* is asked of `s` at the moment `s` has an open head. Held
    /// rather than consumed — unlike the duplicate term, which becomes
    /// structural in `seen_items` and is never asked again — because the answer
    /// is needed on every finality test, every upper bound, every threshold and
    /// every pull.
    domains: purrdf_sparql_eval::AdmittedVec<CandidateDomains>,
    /// What every handed stream attested about the index behind it, read in
    /// [`Self::new`] before a single row was pulled and never read again.
    ///
    /// Held rather than re-asked for the same reason it is read early: a
    /// generation is pinned when the index opens, so one read is the truth for
    /// the whole fusion, and a second read at the end would be a read of
    /// whatever state a bounded stop left the stream in.
    attestations: purrdf_sparql_eval::SharedWorkspace<
        purrdf_sparql_eval::AdmittedOrderedMap<Iri, PfAttestation>,
    >,
    /// What every handed stream declared about the rows it can name, read in
    /// [`Self::new`] before a single row was pulled and never read again.
    ///
    /// Held for the same reason the attestations beside it are, and the reason
    /// is sharper here: a fidelity declaration is a standing fact about the
    /// producer, true from the moment it was registered and unchanged by how
    /// deep this fusion reads. Asking the stream again at the end would ask it
    /// in whatever state a bounded stop left it -- and a stream a
    /// [`TopK`](crate::TopK) stopped never reports again at all, so the answer
    /// would go missing in exactly the runs where the bound made the
    /// approximation matter most.
    fidelities: purrdf_sparql_eval::AdmittedVec<RankFidelity>,
    /// The per-stream invariants the interval arithmetic reads, or `None` for a
    /// fusion in which **no** stream declared itself degraded.
    ///
    /// The absence is the point, exactly as it is for `seen_items` above: every
    /// term this table feeds is zero over undegraded streams, so a fusion none
    /// of whose producers disclosed a shortfall has nothing for it to hold, and
    /// [`Self::score_interval`]'s inflation loop is skipped rather than run to
    /// accumulate zeroes. It also keeps the whole of this precomputation off
    /// the ordinary exhaustive fusion's working set, which `tests/
    /// fusion_frontier_alloc.rs` measures.
    ///
    /// Boxed for the same reason it is optional. The three tables are cold —
    /// read only where a producer disclosed a shortfall — and this engine is
    /// held across an `await`, so carrying them inline would widen every
    /// fusion's state by the width of three collections whether or not any of
    /// them exists.
    degradation: Option<purrdf_sparql_eval::SharedWorkspace<Degradation>>,
    statuses: purrdf_sparql_eval::AdmittedOrderedMap<Iri, ProducerStatus>,
    frontier: purrdf_sparql_eval::AdmittedOrderedMap<CandidateId, CandidateState>,
    /// The frontier filed by what selection asks of it, so a pass of the row
    /// loop reads one key per group rather than one state per candidate. See
    /// [`SelectionIndex`].
    selection: SelectionIndex,
    /// How many index groups, index keys and frontier states selection has
    /// read over this fusion's life: the work [`Self::select_emittable`],
    /// [`Self::observe_exclusions`] and the tie scan in [`Self::next`] did.
    ///
    /// A count and not a time, so it is exact on any machine and is what this
    /// module's tests hold the selection cost to. It changes nothing a caller
    /// is answered, and is surfaced only through this type's `Debug`.
    selection_visits: u64,
    /// Every candidate that has left the frontier by being certified, and the
    /// streams that named it while it was there.
    ///
    /// This is what makes *a fused answer never contains the same entity twice*
    /// an unconditional property of this engine rather than a property of how
    /// deep a caller happened to read. The frontier alone cannot carry it: a
    /// candidate is removed the instant it certifies, so a stream naming it
    /// afterwards would find nothing to collide with and would start a fresh
    /// candidate — the same entity emitted a second time, with a wrong, small
    /// score and a best rank drawn from one stratum instead of all of them.
    ///
    /// Written in [`Self::next`], at the one place a candidate leaves the
    /// frontier, and read in [`Self::pull`], before the frontier is touched.
    /// Nothing else may write it: an entry here means *this row is in the
    /// caller's answer*, and a second author would make that stop being true.
    ///
    /// # What it costs, and why that is the right unit
    ///
    /// One entry per row emitted — the term, and the stream-index set moved out
    /// of the certified [`CandidateState`] rather than allocated afresh. The
    /// module header carries the full argument; the short form is that this
    /// grows with the rows this fusion **returns**, never with the rows it
    /// pulls, so a bounded [`TopK`](crate::TopK) bounds it and a drain pays for
    /// something strictly smaller than the frontier entry it replaces.
    emitted: EmittedTable,
    threshold: RawScore,
    /// Whether the most recently emitted row took its place over a rival it tied
    /// with exactly on score.
    ///
    /// Reported for the *last* row an answer contains, where it is the fact a
    /// caller needs: the rival it beat is precisely the candidate that fell
    /// outside a top-k cut, and only the declared tie-break separated them.
    last_row_won_a_tie: bool,
}

impl<S: RankedStream> fmt::Debug for FusionStream<'_, S> {
    /// Render stratum names, the profile and frontier metadata without inspecting streams.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        struct Strata<'a, S>(&'a [(Iri, S)]);
        impl<S> fmt::Debug for Strata<'_, S> {
            /// List registered stratum IRIs without requiring stream debug rendering.
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_list()
                    .entries(self.0.iter().map(|(iri, _)| iri.as_str()))
                    .finish()
            }
        }
        f.debug_struct("FusionStream")
            .field("strata", &Strata(&self.streams))
            .field("profile", &self.profile)
            .field("frontier_len", &self.frontier.len())
            .field("selection_visits", &self.selection_visits)
            .field("threshold", &self.threshold)
            .finish_non_exhaustive()
    }
}

impl<S: RankedStream> FusionStream<'static, S> {
    /// Build a fusion engine over `streams` under `profile`.
    ///
    /// Every stream's declared contract is read here, before any row is pulled,
    /// through [`RankedStream::contract`] — so what the engine holds, and what
    /// it may certify, is decided by the producers' own declarations rather
    /// than by one law applied to all of them. A stream declaring
    /// [`DuplicatePolicy::Allowed`] gets an identity set to de-duplicate
    /// against; one declaring [`DuplicatePolicy::Unique`] gets none. That term
    /// is consumed here rather than retained, because it is already structural
    /// in `seen_items` and nothing later asks for it again.
    ///
    /// The contract's other term —
    /// [`StreamContract::domains`](crate::StreamContract::domains) — is retained,
    /// because it is asked on every step. It is what lets this engine skip a
    /// stream that *provably* cannot name a candidate when deciding whether
    /// that candidate's score is final, and skipping those streams is the
    /// difference between a top-ten answer that reads a few dozen rows and one
    /// that drains two million. Reading it before the first pull matters for
    /// the same reason the duplicate term is read there: the declaration
    /// governs row one, so a declaration consulted later would be a declaration
    /// that had not applied to the rows already merged under it.
    ///
    /// Every stream's attestation is read here too, and it is read *here*
    /// rather than at the end for a reason the contract does not share: an
    /// index generation is pinned when the index is opened, so the version that
    /// answers the first row is the version that answers the last, and reading
    /// it before the first pull is reading the truth for the whole fusion at
    /// the one instant every stream is guaranteed to be in. Reading it at the
    /// end would instead ask each stream in whatever state this fusion happened
    /// to leave it — and for a stream a bounded top-k stopped, that is a state
    /// with no terminal report at all, so an attested incompleteness would be
    /// lost precisely when the bound made it matter. Unlike the contract, it is
    /// retained: the trailer reports it verbatim and derives both
    /// [`FusionTrailer::exactness`] and [`FusionTrailer::evidence_id`] from it.
    ///
    /// No plan identity is attached; use [`with_plan_id`](Self::with_plan_id) to
    /// name the pinned plan the streams came from. [`fuse`](crate::fuse) does
    /// that for its caller, reading the identity off the streams themselves
    /// through [`RankedStream::plan_id`]. No stream is pulled until the first
    /// [`next`](Self::next) call.
    ///
    /// # Errors
    /// Returns the original native admission, layout or allocation refusal
    /// before any row is pulled.
    pub fn new(streams: Vec<(Iri, S)>, profile: FusionProfile) -> Result<Self, FusionError> {
        Self::with_profile(
            crate::fuse::admit_streams(streams)?,
            purrdf_core::ownership::OwnedOrBorrowed::Owned(profile),
        )
    }
}

impl<'p, S: RankedStream> FusionStream<'p, S> {
    /// Use the caller's exact immutable profile for the engine's admitted lifetime.
    pub(crate) fn borrowed(
        streams: purrdf_sparql_eval::AdmittedVec<(Iri, S)>,
        profile: &'p FusionProfile,
    ) -> Result<Self, FusionError> {
        Self::with_profile(
            streams,
            purrdf_core::ownership::OwnedOrBorrowed::Borrowed(profile),
        )
    }

    pub(crate) fn workspace(&self) -> &purrdf_sparql_eval::WorkspaceCapability {
        &self.workspace
    }

    /// Admit producer declarations once and build the engine for either storage choice.
    fn with_profile(
        streams: purrdf_sparql_eval::AdmittedVec<(Iri, S)>,
        profile: purrdf_core::ownership::OwnedOrBorrowed<'p, FusionProfile>,
    ) -> Result<Self, FusionError> {
        let workspace = streams.workspace().clone();
        let count = streams.len();
        let ordering = if let Some(policy) = profile.ordering() {
            Some(purrdf_sparql_eval::AdmittedVec::try_from_iter_admitted(
                streams.iter().map(|(stratum, stream)| {
                    if stream.score_prefix_bounded() {
                        return Err(FusionError::from(crate::OrderingError::Uncertified { reason: format!("stratum <{stratum}> came from a score-prefix bounded plan; replan with CallerOrdered") }));
                    }
                    let evidence = stream.ordering_evidence().ok_or_else(|| {
                        crate::OrderingError::MissingEvidence {
                            stratum: stratum.as_str().to_owned(),
                        }
                    })?;
                    if evidence.semantics != policy.semantics {
                        return Err(FusionError::from(crate::OrderingError::PolicyMismatch {
                            stratum: stratum.as_str().to_owned(),
                        }));
                    }
                    Ok(crate::OrderingStatus {
                        evidence: evidence.clone_admitted(&workspace)?,
                        unread: stream.unread_key_bound().clone_admitted(&workspace)?,
                    })
                }),
                &workspace,
            )?)
        } else {
            None
        };
        // One read of each contract, both terms taken from it. Asking twice
        // would let a stream answer differently the second time and leave the
        // engine holding two halves of two declarations.
        let contracts = purrdf_sparql_eval::AdmittedVec::from_iter_admitted(
            streams.iter().map(|(_, stream)| stream.contract()),
            &workspace,
        )?;
        let seen_items = purrdf_sparql_eval::AdmittedVec::from_iter_admitted(
            contracts.iter().map(|contract| match contract.duplicates {
                DuplicatePolicy::Unique => None,
                DuplicatePolicy::Allowed => Some(AdmittedOrderedSet::new(&workspace)),
            }),
            &workspace,
        )?;
        // Indexed by stream, exactly as `domains` below is, and for the same
        // reason: every question asked of it during the read is shaped *per
        // stream* -- can stream `s` still withhold from this candidate, did
        // stream `s` over-contribute to it. The trailer re-keys it by stratum
        // at the end, where a caller reads it by name instead.
        let fidelities = purrdf_sparql_eval::AdmittedVec::from_iter_admitted(
            contracts.iter().map(|contract| contract.fidelity.clone()),
            &workspace,
        )?;
        // Read off the same one contract read the two above came from. The basis
        // is the fourth term of that declaration and is taken here, before the
        // first row, for the reason the domains are: it governs row one, and a
        // declaration consulted later would be one that had not applied to the
        // rows already merged under it.
        let exclusion_bases = purrdf_sparql_eval::AdmittedVec::from_iter_admitted(
            contracts.iter().map(|contract| contract.exclusion),
            &workspace,
        )?;
        let exclusion_declared = exclusion_bases
            .iter()
            .copied()
            .any(ExclusionBasis::is_declared);
        let rank_laws = purrdf_sparql_eval::AdmittedVec::from_iter_admitted(
            contracts.iter().map(|contract| contract.rank_law),
            &workspace,
        )?;
        let domains = purrdf_sparql_eval::AdmittedVec::from_iter_admitted(
            contracts.into_iter().map(|contract| contract.domains),
            &workspace,
        )?;
        // Keyed by stratum, exactly as `statuses` is, so the two maps are read
        // under one key. A caller driving this type directly may hand it two
        // streams tagged with one stratum — `fuse` refuses that before pulling
        // — and both maps collapse such a pair the same way rather than
        // disagreeing about how many producers there were.
        // Read once per stream and kept twice: by stream, so each read's
        // settlement is held to its own announcement, and by stratum, which is
        // how the trailer reports it.
        let announced = purrdf_sparql_eval::AdmittedVec::from_iter_admitted(
            streams.iter().map(|(_, stream)| stream.attestation()),
            &workspace,
        )?;
        let attestations = purrdf_sparql_eval::AdmittedOrderedMap::try_from_iter_admitted(
            streams
                .iter()
                .zip(&announced)
                .map(|((stratum, _), attestation)| {
                    Ok((stratum.clone_admitted(&workspace)?, attestation.clone()))
                }),
            &workspace,
        )?;
        let attestations =
            purrdf_sparql_eval::SharedWorkspace::new_admitted(attestations, &workspace)?;
        // The three per-stream invariants the interval arithmetic reads,
        // derived here because they are decided here. Each is a pure function of
        // facts this constructor has already pinned -- the declarations, the
        // attestations and the profile -- and none of them can move once a row
        // is pulled, so deriving them per row would recompute a constant on the
        // one path that runs per emitted row.
        //
        // Held only where something actually declared a shortfall. Over
        // undegraded streams every term they feed is zero, so an ordinary
        // exhaustive fusion carries none of this rather than a table of
        // falsehoods and unread numbers.
        let short = purrdf_sparql_eval::AdmittedVec::from_iter_admitted(
            streams.iter().map(|(stratum, _)| {
                attestations
                    .get(stratum)
                    .is_some_and(|a| matches!(a.service, ServiceLevel::Incomplete { .. }))
            }),
            &workspace,
        )?;
        let degraded = purrdf_sparql_eval::AdmittedVec::from_iter_admitted(
            (0..count).map(|index| fidelities[index].may_omit() || short[index]),
            &workspace,
        )?;
        let degradation = if degraded.contains(&true) {
            let mut stratum_index = purrdf_sparql_eval::AdmittedOrderedMap::new(&workspace);
            for (index, (stratum, _)) in streams.iter().enumerate() {
                // Preserve first-entry ownership for repeated caller strata.
                if !stratum_index.contains_key(stratum) {
                    stratum_index.insert(stratum.clone_admitted(&workspace)?, index)?;
                }
            }
            let rank_one = purrdf_sparql_eval::AdmittedVec::from_iter_admitted(
                streams
                    .iter()
                    .map(|(stratum, _)| Self::rank_one_under(&profile, stratum).ok()),
                &workspace,
            )?;
            Some(purrdf_sparql_eval::SharedWorkspace::new_admitted(
                Degradation {
                    degraded,
                    short,
                    rank_one,
                    stratum_index,
                },
                &workspace,
            )?)
        } else {
            None
        };
        let empty_order_key = ordering
            .as_ref()
            .map(|_| crate::ordering::retain_bytes(&[], &workspace))
            .transpose()?;
        Ok(Self {
            empty_order_key,
            terminal_ordering_failure: None,
            ordering,
            streams,
            profile,
            plan_id: None,
            initialized: false,
            heads: purrdf_sparql_eval::AdmittedVec::from_iter_admitted(
                (0..count).map(|_| None),
                &workspace,
            )?,
            exhausted: purrdf_sparql_eval::AdmittedVec::from_iter_admitted(
                (0..count).map(|_| false),
                &workspace,
            )?,
            last_ranks: purrdf_sparql_eval::AdmittedVec::from_iter_admitted(
                (0..count).map(|_| 0),
                &workspace,
            )?,
            rows_pulled: purrdf_sparql_eval::AdmittedVec::from_iter_admitted(
                (0..count).map(|_| 0),
                &workspace,
            )?,
            rank_laws,
            shared_ranks_observed: purrdf_sparql_eval::AdmittedVec::from_iter_admitted(
                (0..count).map(|_| 0),
                &workspace,
            )?,
            last_contribution: purrdf_sparql_eval::AdmittedVec::from_iter_admitted(
                (0..count).map(|_| None),
                &workspace,
            )?,
            collisions_observed: purrdf_sparql_eval::AdmittedVec::from_iter_admitted(
                (0..count).map(|_| 0),
                &workspace,
            )?,
            exclusion_bases,
            exclusion_declared,
            exclusion_lookups: purrdf_sparql_eval::AdmittedVec::from_iter_admitted(
                (0..count).map(|_| 0),
                &workspace,
            )?,
            announced,
            seen_items,
            domains,
            fidelities,
            attestations,
            degradation,
            statuses: purrdf_sparql_eval::AdmittedOrderedMap::new(&workspace),
            frontier: purrdf_sparql_eval::AdmittedOrderedMap::new(&workspace),
            selection: SelectionIndex::new(&workspace),
            selection_visits: 0,
            emitted: EmittedTable::default(),
            threshold: RawScore::ZERO,
            last_row_won_a_tie: false,
            workspace,
            terminal_failure: None,
            scoped: None,
        })
    }

    /// Attach the pinned plan identity these streams came from.
    #[must_use]
    pub fn with_plan_id(mut self, plan_id: PlanId) -> Self {
        self.plan_id = Some(plan_id);
        self
    }

    /// Admit all original uncertain observations before certifying any row.
    /// They share the original frontier/aggregation law, but never masquerade
    /// as established stream ranks or threshold heads.
    pub(crate) fn retain_scoped(
        &mut self,
        scopes: &[crate::ScopedStratum],
    ) -> Result<purrdf_sparql_eval::QueryEvidence, FusionError> {
        let owner = purrdf_sparql_eval::QueryEvidence::new(&self.workspace)?;
        let mut records: purrdf_sparql_eval::AdmittedOrderedMap<
            (usize, Term),
            purrdf_sparql_eval::RowEvidence,
        > = purrdf_sparql_eval::AdmittedOrderedMap::new(&self.workspace);
        let mut observations = purrdf_sparql_eval::AdmittedVec::new(&self.workspace);
        for scope in scopes {
            let Some(index) = self
                .streams
                .iter()
                .position(|(stratum, _)| stratum.as_str() == scope.stratum.as_ref())
            else {
                continue;
            };
            if !scope.rows.complete()? {
                return Err(purrdf_sparql_eval::NativeDiagnostic::error(
                    purrdf_sparql_eval::NativeDiagnosticKind::Internal,
                    "scoped fusion requires the original complete candidate receipt",
                    &self.workspace,
                )
                .into());
            }
            let columns = crate::execute::CandidateColumns::locate(
                &scope.variables,
                &self.domains[index],
                self.rank_laws[index],
            )
            .map_err(|error| {
                purrdf_sparql_eval::NativeDiagnostic::error(
                    purrdf_sparql_eval::NativeDiagnosticKind::Data,
                    error,
                    &self.workspace,
                )
            })?;
            scope.rows.with_rows(|rows| {
                for row in rows {
                    let evidence = owner.import(&row.evidence)?;
                    let rank = if evidence.is_undecided() {
                        evidence.original_rank().ok_or_else(|| purrdf_sparql_eval::NativeDiagnostic::error(
                            purrdf_sparql_eval::NativeDiagnosticKind::Config,
                            "undecided ranked candidate has no original producer rank",
                            &self.workspace,
                        ))?.get()
                    } else {
                        // Established ranks are supplied by the original stream.
                        1
                    };
                    let (_, item, block) = columns.identity_admitted(&row.cells, rank, &self.workspace)?;
                    let key = (index, item.clone_admitted(&self.workspace)?);
                    let evidence = if let Some(previous) = records.get(&key) {
                        if previous.is_undecided() != evidence.is_undecided() {
                            return Err(purrdf_sparql_eval::NativeDiagnostic::error(
                                purrdf_sparql_eval::NativeDiagnosticKind::Data,
                                "one scoped producer assigned incompatible membership to the same candidate",
                                &self.workspace,
                            ).into());
                        }
                        owner.combine(previous, &evidence, purrdf_core::evidence::EvidenceCombination::Alternatives)?
                    } else {
                        evidence
                    };
                    records.insert(key, evidence.clone())?;
                    if evidence.is_undecided() {
                        self.check_declared_block(index, &block, rank, &item)?;
                        let weight = self.profile.weight(&self.streams[index].0).ok_or_else(|| FusionError::UnknownStratum {
                            stratum: self.streams[index].0.as_str().to_owned(),
                        })?;
                        let contribution = RawScore::from_raw(crate::reciprocal_rank::contribution_under(self.profile.decay(), weight, rank)?.into_raw());
                        let keys = self.streams[index].1.candidate_keys(&item)?;
                        let keys = self.retain_order_keys(index, &item, keys)?;
                        observations.push((index, Head { keys, rank, contribution, item, block }))?;
                    }
                }
                Ok::<_, FusionError>(())
            })??;
        }
        self.scoped = Some(ScopedFusion {
            owner: owner.clone(),
            records,
            output: purrdf_sparql_eval::AdmittedOrderedMap::new(&self.workspace),
        });
        for (index, head) in observations {
            if let Some(seen) = self.seen_items[index].as_mut()
                && !seen.insert(head.item.clone_admitted(&self.workspace)?)?
            {
                let placed = self
                    .frontier
                    .get(&head.item)
                    .and_then(|state| state.block.as_deref());
                self.check_candidate_block(&head.item, index, &head.block, placed)?;
                continue;
            }
            self.merge_head(index, head)?;
        }
        Ok(owner)
    }

    pub(crate) fn row_evidence(
        &self,
        row: &FusedRow,
    ) -> Result<purrdf_sparql_eval::RowEvidence, FusionError> {
        let Some(scoped) = &self.scoped else {
            return Ok(purrdf_sparql_eval::RowEvidence::default());
        };
        scoped.output.get(&row.entity).cloned().ok_or_else(|| {
            purrdf_sparql_eval::NativeDiagnostic::error(
                purrdf_sparql_eval::NativeDiagnosticKind::Internal,
                "certified scoped fused row has no original evidence record",
                &self.workspace,
            )
            .into()
        })
    }

    /// The next certified fused row, or `Ok(None)` when the frontier is empty.
    ///
    /// # Errors
    ///
    /// [`FusionError::Overflow`] when a checked sum leaves the fixed-point
    /// range; [`FusionError::Protocol`] when a stream violates the input
    /// protocol; [`FusionError::MaxContributionsExceeded`] when a candidate is
    /// contributed to more times than there are strata — an invariant
    /// violation, reachable only from a hand-built stream set that repeats a
    /// stratum.
    pub async fn next(&mut self) -> Result<Option<FusedRow>, FusionError> {
        if let Some(error) = &self.terminal_ordering_failure {
            return Err(FusionError::Ordering((**error).clone()));
        }
        if let Some(error) = &self.terminal_failure {
            return Err(FusionError::NativeFailure(error.clone()));
        }
        let result = self.next_inner().await;
        if let Err(FusionError::Ordering(error)) = &result {
            self.terminal_ordering_failure = Some(Box::new(error.clone()));
        }
        if let Err(FusionError::NativeFailure(error)) = &result {
            self.terminal_failure = Some(error.clone());
        }
        result
    }

    async fn next_inner(&mut self) -> Result<Option<FusedRow>, FusionError> {
        self.ensure_initialized().await?;
        loop {
            self.threshold = self.compute_threshold()?;
            // After the threshold and before the certification pass, because the
            // threshold is this phase's budget and certification is what the
            // phase exists to make possible. The threshold itself is unaffected
            // by what is learned here — it bounds an item *nobody* has named, and
            // an exclusion is an observation about a candidate somebody has — so
            // computing it first costs nothing and asking with it in hand is what
            // keeps a candidate that cannot win from being looked up at all.
            self.observe_exclusions().await?;
            let mut visits = 0;
            let selected = self.select_emittable(&mut visits);
            self.selection_visits += visits;
            if let Some(id) = selected? {
                let state = self
                    .frontier
                    .remove(&id)
                    .ok_or_else(|| crate::ProfileRefusal::CandidateVanished { item: id.clone() })?;
                self.unfile(&id, &state)?;
                // Whether this row won its place on score or on the tie-break.
                // Asked here rather than inside `select_emittable`, because that
                // pass settles an exactly-tied rival by the declared order —
                // `outranks` does — so the loser is never a contender by the time
                // a best is chosen. A rival must be final to have been a real
                // contender: one that can still gain rank is not yet tied with
                // anything.
                let mut visits = 0;
                self.last_row_won_a_tie =
                    self.has_final_rival_at(state.lower_bound, state.keys.as_deref(), &mut visits)?;
                self.selection_visits += visits;
                // The candidate leaves the frontier here and nowhere else, so
                // this is the only place the record of its emission can be
                // written. `seen_streams` is **moved** out of a state that is
                // being dropped either way: rebuilding the set would allocate a
                // second copy of something already owned, to hold exactly the
                // same members. The key is cloned because the row carries the
                // term to the caller — one clone per row *emitted*, which is
                // the same unit the map itself is charged in, and not a clone
                // on the per-row-pulled path.
                // Computed before the state is dismantled: it reads
                // `seen_streams`, which is moved out immediately below.
                let interval = self.score_interval(&state)?;
                let order_witness = if let Some(keys) = &state.keys {
                    Some(crate::OrderWitness {
                        semantics: self
                            .profile
                            .ordering()
                            .ok_or_else(|| crate::OrderingError::PolicyMismatch {
                                stratum: "fusion law".to_owned(),
                            })?
                            .semantics
                            .clone_admitted(&self.workspace)?,
                        keys: (**keys).clone(),
                        unseen: self.unseen_order_bound(true)?,
                    })
                } else {
                    None
                };
                let CandidateState {
                    keys,
                    lower_bound,
                    mut contributions,
                    seen_streams,
                    block,
                    asked: _,
                    excluded,
                } = state;
                // `asked` is deliberately dropped with the frontier entry. It is
                // the budget's memory — *have we already paid for this answer* —
                // and a candidate that has left the frontier is never asked
                // again, so keeping it would be keeping a counter nothing reads.
                // `excluded` is the opposite: it is evidence a later row is
                // measured against, so it travels.
                self.emitted.record(
                    id.clone(),
                    EmittedRecord {
                        keys,
                        named_by: seen_streams,
                        block,
                        excluded,
                    },
                    &self.workspace,
                )?;
                contributions
                    .as_mut_slice()
                    .sort_unstable_by(|left, right| {
                        left.0
                            .as_str()
                            .cmp(right.0.as_str())
                            .then(left.1.cmp(&right.1))
                    });
                return Ok(Some(FusedRow {
                    order_witness,
                    entity: id,
                    score: lower_bound.scaled(self.profile.precision()),
                    contributions: purrdf_sparql_eval::SharedWorkspace::new_admitted(
                        purrdf_sparql_eval::AdmittedVec::from_iter_admitted(
                            contributions.into_iter().map(|(stratum, rank, value)| {
                                (stratum, rank, value.scaled(self.profile.precision()))
                            }),
                            &self.workspace,
                        )?,
                        &self.workspace,
                    )?,
                    interval,
                    threshold_witness: self.threshold.scaled(self.profile.precision()),
                }));
            }
            match self.best_head_index() {
                Some(index) => self.pull(index).await?,
                None => {
                    if self.profile.ordering().is_some()
                        && (!self.frontier.is_empty()
                            || !matches!(
                                self.unseen_order_bound(true)?.leading,
                                crate::LeadingBound::Empty
                            ))
                    {
                        return Err(crate::OrderingError::Uncertified {
                            reason: "no remaining readable row can discharge the ordering bounds"
                                .to_owned(),
                        }
                        .into());
                    }
                    return Ok(None);
                }
            }
        }
    }

    /// Close every stream that is still open at the bound reading stopped at,
    /// and return the terminal trailer.
    ///
    /// Every stream this fusion was handed gets a status, and no stream is read
    /// to produce one. A stream that reached its own end already returned a
    /// receipt, which was checked against the rows it emitted
    /// ([`ProtocolError::ForgedReceipt`]) and is reported unchanged. A stream
    /// still holding rows — because the caller stopped certifying, or because
    /// the threshold argument never needed to look further — is closed with
    /// [`ProducerStatus::CeilingReached`] at the contribution of its current
    /// head: the last row read from it, and therefore the inclusive bound above
    /// which it was read completely.
    ///
    /// # A bounded stop rather than a drain
    ///
    /// Draining here would force each producer to utter `Exhausted`, and the
    /// trailer would then say every stratum was complete — which is false
    /// whenever a bound stopped the reading, and expensive exactly when the
    /// bound mattered most: it pulls every row of every stream, so a top-ten
    /// answer over three million-row strata would read three million rows.
    /// §7's memory bound is the whole reason fused enumeration is top-k, and a
    /// terminal report is not allowed to spend it.
    ///
    /// The bounded status is not a weaker claim, it is an honest one. §6 asks
    /// that every producer keep its own status, not that every producer be
    /// exhausted, and "read down to this contribution and no further" is a
    /// status a consumer can act on: it names precisely where this stratum's
    /// evidence ends. Completeness is still asserted only here, never
    /// mid-stream, and still never by the rows a caller happens to hold.
    ///
    /// A producer that never became a stream is not here and cannot be; the
    /// stage that ran it adds it through [`FusionTrailer::completed_with`].
    ///
    /// Nothing is consumed: the streams are left exactly as they were, so a
    /// caller that reads the trailer and then decides to certify further rows
    /// through [`next`](Self::next) still can, and each stream's own receipt
    /// replaces its bounded status if it later reaches the end.
    ///
    /// # Errors
    ///
    /// [`FusionError::Protocol`] when a stream violates the protocol while its
    /// first row is pulled, and [`FusionError::Overflow`] on a checked sum
    /// overflow — both only on a fusion whose streams have not been read at all
    /// yet, because a bound of zero rows must still report a status per
    /// producer.
    pub async fn trailer(&mut self) -> Result<FusionTrailer, FusionError> {
        if let Some(error) = &self.terminal_ordering_failure {
            return Err(FusionError::Ordering((**error).clone()));
        }
        if let Some(error) = &self.terminal_failure {
            return Err(FusionError::NativeFailure(error.clone()));
        }
        let result = self.trailer_inner().await;
        if let Err(FusionError::Ordering(error)) = &result {
            self.terminal_ordering_failure = Some(Box::new(error.clone()));
        }
        if let Err(FusionError::NativeFailure(error)) = &result {
            self.terminal_failure = Some(error.clone());
        }
        result
    }

    async fn trailer_inner(&mut self) -> Result<FusionTrailer, FusionError> {
        self.ensure_initialized().await?;
        // Every stream settles here, the one that ran out and the one this fusion
        // stopped alike: this is the instant each read's extent is final, and for
        // a read produced on demand the first instant its receipt can be whole.
        // Each settlement is held to what its stream announced before its first
        // row, because every row was certified under that announcement.
        let mut rows_materialised =
            purrdf_sparql_eval::AdmittedVec::with_capacity(self.streams.len(), &self.workspace)?;
        for index in 0..self.streams.len() {
            let settlement = {
                let (_, stream) = &mut self.streams[index];
                stream.settle().await
            }?;
            if settlement.attestation != self.announced[index] {
                return Err(ProtocolError::AttestationMoved {
                    stratum: self.streams[index].0.as_str().to_owned(),
                    reason: crate::WitnessError::changed(
                        &self.announced[index],
                        &settlement.attestation,
                        None,
                        &self.workspace,
                    )?,
                }
                .into());
            }
            if let Some(emitted) = settlement.rows_emitted
                && emitted != self.rows_pulled[index]
            {
                return Err(ProtocolError::ForgedReceipt {
                    declared: emitted,
                    actual: self.rows_pulled[index],
                }
                .into());
            }
            self.check_callback_ordering(index)?;
            rows_materialised.push(settlement.rows_materialised)?;
        }
        for index in 0..self.streams.len() {
            // A head is a row already pulled and not yet merged, so its
            // contribution is the lowest this fusion read from the stream;
            // contributions are monotonically non-increasing with rank, so
            // everything above it was read too. A stream with no head has
            // already recorded its own receipt.
            let Some(bound) = self.heads[index].as_ref().map(|head| head.contribution) else {
                continue;
            };
            let stratum = self.streams[index].0.clone_admitted(&self.workspace)?;
            self.statuses.insert(
                stratum,
                ProducerStatus::CeilingReached {
                    bound: bound.scaled(self.profile.precision()),
                },
            )?;
        }
        // Derived per stratum at trailer time, from counters the row loop
        // already maintains. Nothing here runs per row: `separation` is a map
        // lookup on a value the profile derived once at construction, and the
        // other two are reads.
        let mut resolution = purrdf_sparql_eval::AdmittedOrderedMap::new(&self.workspace);
        for index in 0..self.streams.len() {
            let stratum = &self.streams[index].0;
            if let Some(separation) = self.profile.monotone_depth(stratum) {
                resolution.insert(
                    stratum.clone_admitted(&self.workspace)?,
                    StratumResolution {
                        rank_law: self.rank_laws[index],
                        separation,
                        rows_pulled: self.rows_pulled[index],
                        shared_ranks_observed: self.shared_ranks_observed[index],
                        // Zero before the first row; shared ranks may repeat or skip.
                        ranks_pulled: self.last_ranks[index],
                        collisions_observed: self.collisions_observed[index],
                        // A separate counter, never added into the rank
                        // above: a lookup is a point query and not a step
                        // down the ranking, and the receipt this stratum is
                        // held to counts only the rows it emitted in rank
                        // order.
                        exclusion_lookups: self.exclusion_lookups[index],
                        // Settled above, at the instant the read's extent
                        // became final.
                        rows_materialised: rows_materialised[index],
                    },
                )?;
            }
        }
        let resolution =
            purrdf_sparql_eval::SharedWorkspace::new_admitted(resolution, &self.workspace)?;

        // Derived from the two facts pinned at construction -- what each index
        // attested and what each producer declared -- and never from the
        // statuses just written. A stream stopped at a bound has a bounded
        // status and may still have served from a short index or an approximate
        // search; those are separate facts and these are the separate ones, so
        // nothing about how deep this fusion read may reach this derivation.
        //
        // A stratum is degraded when its shortfall is NOT already described by
        // its own status. A depth- or ceiling-stopped stream states what it left
        // unread in the status itself, so it is absent here; a lossy search and
        // a short index announce nothing there and report `Exhausted` like
        // anything else, so they are named here or nowhere.
        let attested_short = |stratum: &Iri| {
            self.attestations
                .get(stratum)
                .is_some_and(|a| matches!(a.service, ServiceLevel::Incomplete { .. }))
        };
        let mut deficit = AdmittedOrderedSet::new(&self.workspace);
        let mut unbounded = AdmittedOrderedSet::new(&self.workspace);
        for (index, (stratum, _)) in self.streams.iter().enumerate() {
            let fidelity = &self.fidelities[index];
            if fidelity.may_omit() || attested_short(stratum) {
                deficit.insert(stratum.clone_admitted(&self.workspace)?)?;
            }
            if fidelity.order_is_unbounded() {
                unbounded.insert(stratum.clone_admitted(&self.workspace)?)?;
            }
        }
        // An index attested short by a stratum that never declared a fidelity --
        // a caller driving `FusionStream` directly can hand such a stream --
        // still degrades the answer, so the attestation map is swept too rather
        // than trusted to be a subset of the declarations.
        for (stratum, attestation) in &self.attestations {
            if matches!(attestation.service, ServiceLevel::Incomplete { .. }) {
                deficit.insert(stratum.clone_admitted(&self.workspace)?)?;
            }
        }
        // The same conservative strata sets: omission can promote later ordinal
        // rows, while faithful shared-rank producers may retain their ranks. They are
        // carried as two sets because a later cause need not -- a stratum
        // stopped early withholds without promoting -- and a consumer that read
        // one set as the whole story would then be wrong in one direction.
        let exactness = if deficit.is_empty() && unbounded.is_empty() {
            ScoreExactness::Exact
        } else {
            let deficit =
                purrdf_sparql_eval::SharedWorkspace::new_admitted(deficit, &self.workspace)?;
            let inflation = deficit.clone();
            let unbounded =
                purrdf_sparql_eval::SharedWorkspace::new_admitted(unbounded, &self.workspace)?;
            ScoreExactness::Estimated {
                deficit,
                inflation,
                unbounded,
            }
        };

        let ordering = if let Some(sources) = &self.ordering {
            let mut values = purrdf_sparql_eval::AdmittedOrderedMap::new(&self.workspace);
            for (index, status) in sources.iter().enumerate() {
                if self.streams[index].1.ordering_evidence().as_ref() != Some(&status.evidence) {
                    return Err(crate::OrderingError::EvidenceChanged {
                        stratum: self.streams[index].0.as_str().to_owned(),
                    }
                    .into());
                }
                values.insert(
                    self.streams[index].0.clone_admitted(&self.workspace)?,
                    crate::OrderingStatus {
                        evidence: status.evidence.clone(),
                        unread: self.effective_key_bound(index, true),
                    },
                )?;
            }
            Some(values)
        } else {
            None
        };
        let ordering = ordering
            .map(|values| {
                purrdf_sparql_eval::SharedWorkspace::new_admitted(values, &self.workspace)
            })
            .transpose()?;
        Ok(FusionTrailer {
            unemitted_order: self.unemitted_order_bound()?,
            precision: self.profile.precision(),
            statuses: purrdf_sparql_eval::SharedWorkspace::new_admitted(
                purrdf_sparql_eval::AdmittedOrderedMap::try_from_iter_admitted(
                    self.statuses.iter().map(|(stratum, status)| {
                        Ok((
                            stratum.clone_admitted(&self.workspace)?,
                            status.clone_admitted(&self.workspace)?,
                        ))
                    }),
                    &self.workspace,
                )?,
                &self.workspace,
            )?,
            // Digested through the one encoder the trailer's own
            // `evidence_canonical_bytes` calls, so the identity in an answer
            // and the identity a holder of that answer re-derives cannot come
            // from two encodings that drifted apart.
            evidence_id: EvidenceId::from_record(|hasher| {
                write_ordered_evidence(
                    &mut Writer::digest(hasher),
                    || self.attestations.iter(),
                    || resolution.iter(),
                    ordering.as_deref(),
                );
            }),
            ordering,
            attestations: self.attestations.clone(),
            fidelities: purrdf_sparql_eval::SharedWorkspace::new_admitted(
                purrdf_sparql_eval::AdmittedOrderedMap::try_from_iter_admitted(
                    self.streams
                        .iter()
                        .enumerate()
                        .map(|(index, (stratum, _))| {
                            Ok((
                                stratum.clone_admitted(&self.workspace)?,
                                self.fidelities[index].clone(),
                            ))
                        }),
                    &self.workspace,
                )?,
                &self.workspace,
            )?,
            exactness,
            plan_id: self.plan_id,
            profile_id: self.profile.id(),
            resolution,
            // Keyed like `attestations`, from the same pre-pull read, so a pair
            // of streams a caller tagged with one stratum collapses the same
            // way in both maps rather than making them disagree about how many
            // producers there were.
            domains: purrdf_sparql_eval::SharedWorkspace::new_admitted(
                purrdf_sparql_eval::AdmittedOrderedMap::try_from_iter_admitted(
                    self.streams
                        .iter()
                        .enumerate()
                        .map(|(index, (stratum, _))| {
                            Ok((
                                stratum.clone_admitted(&self.workspace)?,
                                self.domains[index].clone(),
                            ))
                        }),
                    &self.workspace,
                )?,
                &self.workspace,
            )?,
            // The same pre-pull read, keyed the same way, for the reason the map
            // above is: the two declarations answer one question by two means
            // and a reader auditing a shortened read needs both.
            exclusion_bases: purrdf_sparql_eval::SharedWorkspace::new_admitted(
                purrdf_sparql_eval::AdmittedOrderedMap::try_from_iter_admitted(
                    self.streams
                        .iter()
                        .enumerate()
                        .map(|(index, (stratum, _))| {
                            Ok((
                                stratum.clone_admitted(&self.workspace)?,
                                self.exclusion_bases[index],
                            ))
                        }),
                    &self.workspace,
                )?,
                &self.workspace,
            )?,
            cut_on_a_tie: self.last_row_won_a_tie,
            // Computed here because every term of it is a fact of the fusion --
            // the open heads, the profile's rank-one awards, the frontier -- and
            // none of them survives into a row. The trailer is the last moment
            // any of it can be read.
            unemitted_ceiling: self.unemitted_ceiling()?,
        })
    }

    /// The highest true score a candidate this fusion has **not** emitted could
    /// have, or `None` where no finite such bound exists.
    ///
    /// The term [`FusionTrailer::certain_prefix`] cannot derive from the rows,
    /// because it is about the candidates that are not among them. Two
    /// populations, and the answer is the larger of the two bounds, since a
    /// bound over a union is the maximum of the bounds over its parts:
    ///
    /// * **never named by any stream.** [`Self::compute_threshold`] is already
    ///   this engine's own bound on such a candidate — it is asked of no
    ///   particular candidate and maximizes over every block one could lie in —
    ///   and what it cannot see is the strata that may have failed to name it at
    ///   all. Each degraded stratum is therefore charged its rank-one
    ///   contribution, whether it is open or exhausted: a stratum that
    ///   could have missed the candidate could have missed it at rank one. A
    ///   degraded stream is charged once at rank one instead of its live
    ///   head. Domain declarations still narrow which blocks it may name.
    /// * **named, and never certified** — still in the frontier when reading
    ///   stopped, either because the caller's [`TopK`](crate::TopK) was
    ///   satisfied or because nothing settled it. This is the population an
    ///   unseen-item threshold says nothing about, because such a candidate has
    ///   already accumulated score the threshold does not describe. Its ceiling
    ///   is what it has plus what it is still owed, which is exactly
    ///   [`Self::score_interval`]'s deficit — the same term
    ///   [`FusedRow::interval`] reports for an emitted row, read here for a row
    ///   that was never emitted.
    ///
    /// # Why the frontier term is not optional
    ///
    /// Without it the claim is false on the ordinary bounded search. A top-k
    /// fusion leaves behind exactly the candidates that lost to the last emitted
    /// row, and a rival that lost by a hair while a lossy stratum had never
    /// named it is precisely the rival whose true score exceeds the emitted
    /// row's floor. The threshold cannot bound it: the threshold bounds what an
    /// *unseen* item could still collect, and this one is not unseen.
    ///
    /// # The refusal
    ///
    /// A perturbed order means an emitted rank bounds nothing, so nothing bounds
    /// what such a stratum could have contributed to a candidate this fusion did
    /// not certify. [`ScoreInterval::Unbounded`] makes that refusal for a row
    /// such a stratum named; `None` is the same refusal for the rows it did not,
    /// and the strata responsible are already named in
    /// [`FusionTrailer::exactness`].
    ///
    /// # Cost
    ///
    /// One pass over the frontier, once, at the end of a fusion — not on the row
    /// loop. [`Self::score_interval`] is the same read the emission path already
    /// performs per row, and it allocates nothing on the bounded path.
    fn unemitted_ceiling(&self) -> Result<Option<Score>, FusionError> {
        if self.fidelities.iter().any(RankFidelity::order_is_unbounded) {
            return Ok(None);
        }

        let mut ceiling = self.compute_threshold_under(true)?;

        for state in self.frontier.values() {
            let ScoreInterval::Bounded { deficit, .. } = self.score_interval(state)? else {
                // Unreachable under the guard above -- an interval is unbounded
                // only where a namer declared a perturbed order -- and answered
                // as the refusal it would be rather than by a bound that assumed
                // it away.
                return Ok(None);
            };
            let reach = state
                .lower_bound
                .checked_add(RawScore::from_raw(deficit.into_raw()))
                .map_err(|_| FusionError::Overflow)?;
            if reach > ceiling {
                ceiling = reach;
            }
        }

        Ok(Some(ceiling.scaled(self.profile.precision())))
    }

    /// Pull the first head of every stream.
    async fn ensure_initialized(&mut self) -> Result<(), FusionError> {
        if self.initialized {
            return Ok(());
        }
        for index in 0..self.streams.len() {
            self.heads[index] = self.fetch(index).await?;
        }
        self.initialized = true;
        Ok(())
    }

    fn check_ordering_evidence(&self, index: usize) -> Result<(), FusionError> {
        let Some(statuses) = &self.ordering else {
            return Ok(());
        };
        if self.streams[index].1.ordering_evidence().as_ref() != Some(&statuses[index].evidence) {
            return Err(crate::OrderingError::EvidenceChanged {
                stratum: self.streams[index].0.as_str().to_owned(),
            }
            .into());
        }
        Ok(())
    }

    fn check_callback_ordering(&mut self, index: usize) -> Result<(), FusionError> {
        self.check_ordering_evidence(index)?;
        if self.exhausted[index] {
            return Ok(());
        }
        let Some(statuses) = &mut self.ordering else {
            return Ok(());
        };
        let next = self.streams[index].1.unread_key_bound();
        match next.cmp_best(&statuses[index].unread) {
            core::cmp::Ordering::Less => {
                return Err(crate::OrderingError::BoundLoosened {
                    stratum: self.streams[index].0.as_str().to_owned(),
                }
                .into());
            }
            core::cmp::Ordering::Greater => {
                statuses[index].unread = next.clone_admitted(&self.workspace)?;
            }
            core::cmp::Ordering::Equal => {}
        }
        Ok(())
    }

    fn refresh_ordering(
        &mut self,
        index: usize,
        returned: Option<&[u8]>,
    ) -> Result<(), FusionError> {
        self.check_ordering_evidence(index)?;
        let Some(statuses) = &mut self.ordering else {
            return Ok(());
        };
        let stratum = self.streams[index].0.as_str();
        let stream = &self.streams[index].1;
        let status = &mut statuses[index];
        if let Some(key) = returned {
            if !status.unread.permits(key) || !status.evidence.domain.permits(key) {
                return Err(crate::OrderingError::BoundViolated {
                    stratum: stratum.to_owned(),
                }
                .into());
            }
            let next = stream.unread_key_bound();
            if next.cmp_best(&status.unread).is_lt() {
                return Err(crate::OrderingError::BoundLoosened {
                    stratum: stratum.to_owned(),
                }
                .into());
            }
            status.unread = next.clone_admitted(&self.workspace)?;
        } else {
            // This read has no further offered rows. Its persistent domain
            // evidence, rather than this suffix, bounds rows it may have missed.
            status.unread = crate::LeadingBound::Empty;
        }
        Ok(())
    }

    fn check_order_keys(
        &mut self,
        index: usize,
        item: &Term,
        keys: Option<crate::CandidateKeys>,
    ) -> Result<Option<purrdf_sparql_eval::SharedWorkspace<crate::CandidateKeys>>, FusionError>
    {
        let keys = self.retain_order_keys(index, item, keys)?;
        if let Some(keys) = &keys {
            self.refresh_ordering(index, Some(&keys.leading))?;
        }
        Ok(keys)
    }

    fn retain_order_keys(
        &self,
        index: usize,
        item: &Term,
        keys: Option<crate::CandidateKeys>,
    ) -> Result<Option<purrdf_sparql_eval::SharedWorkspace<crate::CandidateKeys>>, FusionError>
    {
        self.validate_order_keys(index, item, keys.as_ref())?;
        keys.map(|keys| {
            purrdf_sparql_eval::SharedWorkspace::new_admitted(
                keys.clone_admitted(&self.workspace)?,
                &self.workspace,
            )
        })
        .transpose()
        .map_err(FusionError::from)
    }

    fn validate_order_keys(
        &self,
        index: usize,
        item: &Term,
        keys: Option<&crate::CandidateKeys>,
    ) -> Result<(), FusionError> {
        let Some(policy) = self.profile.ordering() else {
            if keys.is_some() {
                return Err(crate::OrderingError::PolicyMismatch {
                    stratum: self.streams[index].0.as_str().to_owned(),
                }
                .into());
            }
            return Ok(());
        };
        let keys = keys.ok_or_else(|| crate::OrderingError::MissingKey {
            item: item.as_str().to_owned(),
        })?;
        if !policy.leading && !keys.leading.is_empty() {
            return Err(crate::OrderingError::UnexpectedLeadingKey {
                item: item.as_str().to_owned(),
            }
            .into());
        }
        let prior = self
            .frontier
            .get(item)
            .and_then(|state| state.keys.as_deref())
            .or_else(|| {
                self.emitted
                    .get(item)
                    .and_then(|state| state.keys.as_deref())
            })
            .or_else(|| {
                self.heads
                    .iter()
                    .flatten()
                    .find(|head| &head.item == item)
                    .and_then(|head| head.keys.as_deref())
            });
        if prior.is_some_and(|prior| prior != keys) {
            return Err(crate::OrderingError::ConflictingKey {
                item: item.as_str().to_owned(),
            }
            .into());
        }
        Ok(())
    }

    fn source_may_have_missing(&self, index: usize) -> bool {
        self.degradation
            .as_ref()
            .is_some_and(|degradation| degradation.degraded[index])
            || (self.heads[index].is_none()
                && self
                    .statuses
                    .get(&self.streams[index].0)
                    .is_some_and(|status| !matches!(status, ProducerStatus::Exhausted { .. })))
    }

    fn effective_key_bound(&self, index: usize, include_missing: bool) -> crate::LeadingBound {
        use crate::LeadingBound;
        let Some(ordering) = &self.ordering else {
            return if self.heads[index].is_some() {
                LeadingBound::Unbounded
            } else {
                LeadingBound::Empty
            };
        };
        let policy = self.profile.ordering();
        if policy.is_some_and(|policy| !policy.leading) {
            return if self.heads[index].is_some()
                || (include_missing && self.source_may_have_missing(index))
            {
                self.empty_order_key
                    .as_ref()
                    .map_or(LeadingBound::Unbounded, |key| {
                        LeadingBound::Inclusive(key.clone())
                    })
            } else {
                LeadingBound::Empty
            };
        }
        let status = &ordering[index];
        let mut bound = status.unread.clone();
        if let Some(head) = &self.heads[index] {
            bound = bound.union(head.keys.as_ref().map_or(LeadingBound::Unbounded, |keys| {
                LeadingBound::Inclusive(keys.leading.clone())
            }));
        }
        if include_missing && self.source_may_have_missing(index) {
            bound = bound.union(status.evidence.domain.clone());
        }
        bound
    }

    fn unseen_order_bound(&self, include_missing: bool) -> Result<crate::OrderBound, FusionError> {
        let mut leading = crate::LeadingBound::Empty;
        for index in 0..self.streams.len() {
            leading = leading.union(self.effective_key_bound(index, include_missing));
        }
        let mut score = self.compute_threshold_under(include_missing)?;
        if include_missing {
            for index in 0..self.streams.len() {
                let degraded = self
                    .degradation
                    .as_ref()
                    .is_some_and(|degradation| degradation.degraded[index]);
                if !degraded && self.source_may_have_missing(index) && self.heads[index].is_none() {
                    score = score.checked_add(self.rank_one_contribution(index)?)?;
                }
            }
        }
        Ok(crate::OrderBound {
            leading,
            score: if include_missing
                && self.fidelities.iter().any(RankFidelity::order_is_unbounded)
            {
                None
            } else {
                Some(score.scaled(self.profile.precision()))
            },
            tail: None,
        })
    }

    fn clears_unseen(
        &self,
        keys: Option<&crate::CandidateKeys>,
        score: RawScore,
        id: &Term,
    ) -> Result<bool, FusionError> {
        match keys {
            Some(keys) => self.unseen_order_bound(true)?.is_after(
                keys,
                score.scaled(self.profile.precision()),
                id,
            ),
            None => Ok(!self.heads.iter().any(Option::is_some) || score > self.threshold),
        }
    }

    fn unemitted_order_bound(&self) -> Result<Option<crate::OrderBound>, FusionError> {
        if self.profile.ordering().is_none() {
            return Ok(None);
        }
        let mut bound = self.unseen_order_bound(true)?;
        for (id, state) in &self.frontier {
            let keys = state
                .keys
                .as_ref()
                .ok_or_else(|| crate::OrderingError::MissingKey {
                    item: id.as_str().to_owned(),
                })?;
            let score = match self.score_interval(state)? {
                ScoreInterval::Bounded { deficit, .. } => Some(
                    state
                        .lower_bound
                        .scaled(self.profile.precision())
                        .checked_add(deficit)?,
                ),
                ScoreInterval::Unbounded { .. } => None,
            };
            bound = bound.union(crate::OrderBound {
                leading: crate::LeadingBound::Inclusive(keys.leading.clone()),
                score,
                tail: Some((keys.tie.clone(), id.clone())),
            });
        }
        Ok(Some(bound))
    }

    /// Pull and validate rows from stream `index` until one of them is a head,
    /// or the stream ends.
    ///
    /// Validation is the whole point of the boundary: rank contiguity, the
    /// profile's contribution value, the declared duplicate handling, and a
    /// consistent terminal receipt. Every one of those
    /// is checked on every row the producer emits — including a row this function
    /// then drops as a declared duplicate, because a dropped row is still a row
    /// the producer made claims about, and a claim nobody checks is a hole a
    /// permissive policy could be used to hide a bad row in.
    ///
    /// # Why this loops
    ///
    /// Under [`DuplicatePolicy::Allowed`] a repeat contributes nothing: the item
    /// already holds this stratum's best rank, which is its first and lowest,
    /// and counting it again would add a second contribution for one stratum.
    /// So the row is validated and discarded, and the loop goes on to the next
    /// one. A discarded row never becomes a head, so nothing downstream has to
    /// know a stream repeats at all — including the frontier's own
    /// once-per-stream check, which stays the exact refusal it was.
    ///
    /// The producer is still charged for it. The rank counter advances, the
    /// collision baseline advances, and `rows_pulled` counts it, so the terminal
    /// receipt is still measured against every row the producer actually emitted
    /// ([`ProtocolError::ForgedReceipt`]).
    async fn fetch(&mut self, index: usize) -> Result<Option<Head>, FusionError> {
        loop {
            let pulled = {
                let (_, stream) = &mut self.streams[index];
                stream.next().await
            };
            let Some(RankedRow {
                rank,
                contribution: producer_contribution,
                item,
                block,
                order_keys,
            }) = pulled?
            else {
                let receipt = {
                    let (_, stream) = &mut self.streams[index];
                    stream.receipt().await
                }?;
                self.finish(index, receipt)?;
                self.refresh_ordering(index, None)?;
                return Ok(None);
            };

            let expected_rank = self.last_ranks[index];
            crate::ranked_stream::validate_rank(self.rank_laws[index], expected_rank, rank)?;
            // The stratum is read by reference, not cloned: an `Iri` owns its
            // text, so cloning one here would be a heap allocation on every row
            // every stream emits, to serve a lookup that only borrows and an
            // error arm that is taken once at most.
            let weight = {
                let stratum = &self.streams[index].0;
                self.profile
                    .weight(stratum)
                    .ok_or_else(|| FusionError::UnknownStratum {
                        stratum: stratum.as_str().to_owned(),
                    })?
            };
            let expected =
                crate::reciprocal_rank::contribution_under(self.profile.decay(), weight, rank)?;
            if producer_contribution != expected {
                return Err(ProtocolError::ContributionMismatch {
                    expected,
                    got: producer_contribution,
                }
                .into());
            }

            // The row's own claim about where it came from, measured against the
            // promise this stream made at registration and against nothing else
            // — a candidate this row collides with is `pull`'s question, and it
            // is asked there because it cannot be asked one row at a time.
            //
            // Checked on every row the producer emits, including one this
            // function is about to drop as a declared duplicate, for the reason
            // the rank and the contribution are: a dropped row is still a row
            // the producer made claims about, and an unchecked claim is a hole a
            // permissive duplicate policy could hide a false placement in.
            self.check_declared_block(index, &block, rank, &item)?;

            // Ordered after the re-derivation on purpose: the collision count is
            // a claim about the *profile's* value at this rank, so it must run
            // on a value already proven to be that one. A forged contribution is
            // rejected above as the mismatch it is, rather than counted as a
            // shape of the decay curve.
            if rank == expected_rank {
                self.shared_ranks_observed[index] += 1;
            } else {
                self.count_collision(index, RawScore::from_raw(producer_contribution.into_raw()));
            }

            self.last_contribution[index] =
                Some(RawScore::from_raw(producer_contribution.into_raw()));
            self.last_ranks[index] = rank;
            self.rows_pulled[index] += 1;

            let item: Term = item.into();
            let keys = self.check_order_keys(index, &item, order_keys)?;
            let repeated = match self.seen_items[index].as_mut() {
                // `Unique`: the producer promised no repeats, so there is no
                // per-stream identity set to consult and none to grow — that
                // set is exactly what this arm declines to pay for, and it is
                // the structure that would grow with every row this stream
                // emits. The promise is not thereby unchecked: `pull` refuses a
                // repeat whether the earlier occurrence is still a frontier
                // candidate or has already been certified and emitted, from
                // state the engine keeps per *emitted row* rather than per
                // pulled row. See [`Self::pull`].
                //
                // Nothing is dropped here, which is the difference that matters
                // to a caller: under this declaration a repeat becomes a
                // refusal naming the item and the stratum, not a silently
                // discarded row.
                None => false,
                // `Allowed`: the producer said repeats happen and the consumer
                // must de-duplicate, so the consumer de-duplicates. The insert's
                // own answer is the test, so the repeat costs one set operation
                // rather than a lookup and an insert.
                Some(seen) => !seen.insert(item.clone())?,
            };
            if !repeated {
                return Ok(Some(Head {
                    keys,
                    rank,
                    contribution: RawScore::from_raw(expected.into_raw()),
                    item,
                    block,
                }));
            }
            // The row is about to be discarded as a declared duplicate, and its
            // placement is checked first — this is the one row whose block
            // `pull` will never see, because a dropped row never becomes a head.
            // Discarding the claim with the row would leave a hole exactly
            // where a permissive duplicate policy could hide a false placement:
            // a stream could name a candidate in one block, then name it again
            // in another, and the second claim would vanish with the row that
            // carried it. The candidate it collides with is looked up wherever
            // it now lives, frontier or emitted, so the check does not lapse
            // when the row is certified.
            self.check_candidate_block(&item, index, &block, self.placed_block(&item))?;
        }
    }

    /// Count the adjacent ranks the profile's arithmetic can no longer
    /// separate.
    ///
    /// This measures; it refuses nothing, and there is nothing here left for it
    /// to refuse. By the time a value reaches this function it has been proven
    /// equal to `contribution_under(decay, weight, rank)` and the ranks that
    /// produced it have advanced under the declared law, so the sequence is the
    /// profile's own curve read left to right — and that curve never rises (see
    /// [`ProtocolError::ContributionMismatch`], which is where a rising value is
    /// actually caught, as the wrong number it is). A comparison for a rise here
    /// would be a branch no input can take.
    ///
    /// Equality is **measured, not refused**. An equal adjacent pair carries no
    /// information about the producer at all: it says the profile's fixed-point
    /// decay stopped separating those two ranks at this depth, which is a
    /// property of `(decay rule, K, weight, depth)`. Refusing it rejected
    /// conforming streams for the consumer's own quantization. The count is
    /// reported per stratum in the fused trailer, where it is an exact
    /// observation rather than a bound inferred from the profile.
    fn count_collision(&mut self, index: usize, contribution: RawScore) {
        if self.last_contribution[index] == Some(contribution) {
            self.collisions_observed[index] += 1;
        }
    }

    /// Record a terminal receipt, refusing one the rows contradict.
    ///
    /// Every receipt that states a count is measured against the rows this
    /// fusion actually pulled. [`ProducerReceipt::Exhausted`] states how many rows it
    /// emitted; [`ProducerReceipt::DepthReached`],
    /// [`ProducerReceipt::RowBoundReached`] and
    /// [`ProducerReceipt::SuppliedQueryEnded`] state the last rank it emitted,
    /// checked independently from row count under both rank laws. A producer may stop at the depth it
    /// was given or at the bound it declared, and a caller may run a query of its own;
    /// none of them may miscount what was emitted, and the licence to stop reading is
    /// deliberately not also a licence to
    /// misreport. What fusion cannot check is the claim about rows nobody pulled:
    /// that a depth-stopped stream still held rows below its last rank is the
    /// producer's word, and a stream stopped at its own declared bound or inside a
    /// caller's own text makes no claim there at all — which is exactly why those
    /// endings are not `Exhausted`.
    fn finish(&mut self, index: usize, receipt: ProducerReceipt) -> Result<(), FusionError> {
        if let ProducerReceipt::CeilingReached { bound } = &receipt {
            bound.require_precision(self.profile.precision())?;
        }
        let actual = self.rows_pulled[index];
        crate::ranked_stream::validate_receipt(&receipt, actual, self.last_ranks[index])?;
        let stratum = self.streams[index].0.clone_admitted(&self.workspace)?;
        self.exhausted[index] = true;
        self.heads[index] = None;
        let status = ProducerStatus::from(receipt).clone_admitted(&self.workspace)?;
        self.statuses.insert(stratum, status)?;
        Ok(())
    }

    /// The index of the stream whose head has the highest contribution.
    fn best_head_index(&self) -> Option<usize> {
        let mut best: Option<(usize, RawScore)> = None;
        for (index, head) in self.heads.iter().enumerate() {
            let Some(head) = head else { continue };
            match best {
                None => best = Some((index, head.contribution)),
                Some((best_index, best_contribution)) => {
                    if head.contribution > best_contribution
                        || (head.contribution == best_contribution && index < best_index)
                    {
                        best = Some((index, head.contribution));
                    }
                }
            }
        }
        best.map(|(index, _)| index)
    }

    /// The threshold `T`: the most an item nobody has named yet could score.
    ///
    /// The largest, over the blocks of the candidate universe the open streams
    /// can still reach, of the summed contribution of the open heads that can
    /// reach that block. Every [`CandidateDomains::Unrestricted`] head counts
    /// in every block's sum, because such a stream may name anything.
    ///
    /// # Why the largest per-block sum, and not the global sum
    ///
    /// Because `T` bounds the score of an item **not yet in the frontier**, and
    /// such an item lies in exactly one block ([`DomainTag`] is a block of a
    /// partition). So the only contributions it can still collect are those of
    /// the streams that can reach *its* block, and the tightest sound bound is
    /// the best that any single block offers. Summing every head instead would
    /// also be sound — it is an upper bound of this one — but it is a looser
    /// bound, and a threshold that is too high is precisely what stops
    /// certification: no candidate rises above it, nothing is emitted, and the
    /// fusion pulls rows it had no need for. That is the drain this whole
    /// mechanism removes, so leaving it in the threshold would give the rest of
    /// the work back.
    ///
    /// A per-*candidate* sum would be tighter still and is not available here:
    /// this bound is about items nobody has seen, and there is no candidate to
    /// take a domain from. Using a frontier candidate's narrowed `Dom(x)` would
    /// bound the unseen items by what some *other* item's namers declared,
    /// which is unsound.
    ///
    /// # It reduces exactly to the old sum
    ///
    /// When every open stream declares `Unrestricted` there are no blocks to
    /// range over, the `Unrestricted` running sum is the sum of every open
    /// head, and that is the answer — the identical value this function
    /// returned before domains existed, for every fusion that does not declare
    /// them.
    ///
    /// # The axiom is verified as far as the rows reach, not trusted
    ///
    /// "An item not yet in the frontier lies in exactly one block" is the axiom
    /// this bound is sound under, and it is a fact about the host's corpus that
    /// no consumer can derive. It is not taken on faith either: every row a
    /// restricted stream emits names the block it was drawn from, every named
    /// block is held against that stream's own declaration
    /// ([`ProtocolError::UnbackedDomainDeclaration`],
    /// [`ProtocolError::BlockOutsideDeclaredDomain`]), and two rows that place
    /// one candidate in two blocks refuse the fusion outright
    /// ([`ProtocolError::CandidateInTwoBlocks`]) instead of letting this bound
    /// under-count what that candidate could still collect. A tagging that
    /// violates the axiom therefore fails loudly rather than producing a
    /// plausible order.
    ///
    /// What is **not** verified is a violation among rows nobody pulled. Two
    /// streams that would have placed one candidate in two blocks at ranks this
    /// fusion never reached leave no trace here, and the bound stays as sound as
    /// the tagging was. That is the identical standard
    /// [`ProtocolError::OutsideDeclaredDomain`] and the
    /// [`DuplicatePolicy::Unique`] promise already meet — a promise about unread
    /// rows is checked where the rows arrive, and reading further to check it
    /// would spend exactly the reading the declaration exists to save.
    fn compute_threshold(&self) -> Result<RawScore, FusionError> {
        self.compute_threshold_under(false)
    }

    // A degraded producer is charged once, at rank one, even while it has a
    // live head. The observed head and the missing-row bound are alternatives
    // for one stratum's contribution, never two independent contributions.
    fn compute_threshold_under(&self, include_degraded: bool) -> Result<RawScore, FusionError> {
        let contribution_at = |index: usize| -> Result<Option<RawScore>, FusionError> {
            if include_degraded && self.is_degraded(index) {
                self.rank_one_contribution(index).map(Some)
            } else {
                Ok(self.heads[index].as_ref().map(|head| head.contribution))
            }
        };
        // The floor of every block's sum: a stream that may name anything may
        // name the unseen item, whichever block it is in. It is also the whole
        // answer when no open stream restricts itself, and the honest bound for
        // an unseen item lying in a block no restricted stream declared.
        let mut unrestricted = RawScore::ZERO;
        for index in 0..self.heads.len() {
            let Some(contribution) = contribution_at(index)? else {
                continue;
            };
            if matches!(self.domains[index], CandidateDomains::Unrestricted) {
                unrestricted = unrestricted
                    .checked_add(contribution)
                    .map_err(|_| FusionError::Overflow)?;
            }
        }
        let mut threshold = unrestricted;
        // Every block any open restricted stream named is a block an unseen
        // item could be in, and no other block can beat the floor above.
        // Collected into an ordered set so the scan is over distinct tags and
        // is identical on every target.
        let mut blocks = AdmittedOrderedSet::new(&self.workspace);
        for index in 0..self.heads.len() {
            if contribution_at(index)?.is_none() {
                continue;
            }
            if let Some(tags) = self.domains[index].tags() {
                for tag in tags {
                    blocks.insert(tag)?;
                }
            }
        }
        for &block in blocks.iter() {
            let mut sum = unrestricted;
            for index in 0..self.heads.len() {
                let Some(contribution) = contribution_at(index)? else {
                    continue;
                };
                match &self.domains[index] {
                    // Already counted in the floor.
                    CandidateDomains::Unrestricted => {}
                    CandidateDomains::Within(tags) => {
                        if tags.contains(block) {
                            sum = sum
                                .checked_add(contribution)
                                .map_err(|_| FusionError::Overflow)?;
                        }
                    }
                }
            }
            if sum > threshold {
                threshold = sum;
            }
        }
        Ok(threshold)
    }

    /// Whether `state`'s score is final: no stream that could still name it is
    /// open.
    ///
    /// Membership, not arithmetic. `U(x) == L(x)` was standing in for this
    /// question and cannot answer it: a live head whose contribution is
    /// [`RawScore::ZERO`] adds nothing to the sum, so an open stream that has not
    /// yet reached `x` is indistinguishable from an exhausted one. Certifying
    /// on that sum emits `x` and removes it from the frontier while a stream
    /// that could still name it is open — a candidate certified on a score that
    /// was not yet final, from a conforming producer under a legal profile.
    ///
    /// Two things rest on this being the membership test. The obvious one is
    /// the score: `x` is emitted having been paid a contribution it had not
    /// yet received. The second is [`Self::pull`]'s impossibility proof for the
    /// post-emission duplicate check — `named_by` is the `seen_streams` of the
    /// certifying moment, and it is only because certification requires *no
    /// open unseen stream* that a later name from an unseen stream is
    /// contradictory rather than routine. Under the arithmetic gate that arm
    /// would be reachable by ordinary input.
    ///
    /// A zero contribution is not hypothetical. The profile admits any weight
    /// strictly above zero, and
    /// [`contribution`](crate::reciprocal_rank::contribution) truncates toward
    /// zero at the declared scale, so a weight small enough that
    /// `w · trunc(S / (K + r))` falls below one unit of the scale contributes
    /// exactly zero at every rank — a legal profile, and a stream whose every
    /// row is live evidence that adds nothing to any sum.
    ///
    /// The structural test is strictly the stronger one: no open stream implies
    /// every absent contribution is zero, so everything this admits `U == L`
    /// admitted too. The two differ on exactly the candidates the arithmetic
    /// was wrong about, which is why no ordinary fusion certifies a row later
    /// than it did — where every live head contributes something, `U(x) > L(x)`
    /// held for precisely the candidates this rejects.
    ///
    /// What it does cost is the degenerate profile itself: a stratum that
    /// contributes zero at every rank has to be read to its end before any
    /// candidate it might still name can certify, because every one of its rows
    /// can still change a best rank and a provenance list even though none can
    /// change a score. That is the price of a weight the caller declared and the
    /// scale cannot represent, and it is paid in pulls rather than in wrong
    /// answers.
    ///
    /// # The declared-domain clause ADDS a licence; it weakens no test
    ///
    /// "Could still name it" is answered by two facts, not one. A stream can
    /// still name `x` when it is open **and** its declared domains meet
    /// `Dom(x)` — where `Dom(x)` is the intersection of the declarations of the
    /// streams that already named `x`. A stream whose declaration cannot reach
    /// `Dom(x)` is not a stream this test is unsure about: it is a stream that
    /// has promised, at registration, never to name this candidate, and a
    /// stream that breaks that promise is refused in [`Self::pull`] before it
    /// can reach any of this.
    ///
    /// So nothing above is relaxed. For every stream that *can* name `x` the
    /// test is the same membership question it has always been, zero-valued
    /// heads included, and both arguments that rest on it survive intact:
    ///
    /// * the score, because a skipped stream is one whose contribution to `x`
    ///   is not merely zero but impossible; and
    /// * [`Self::pull`]'s impossibility proof for the post-emission duplicate
    ///   check, which now has two ways to reach its contradiction rather than
    ///   one — the stream was finished, or the stream was outside `Dom(x)` and
    ///   was refused at the domain gate that runs first. Neither arm lets a
    ///   conforming stream name a certified candidate it had not contributed
    ///   to.
    ///
    /// Where every stream declares [`CandidateDomains::Unrestricted`] the extra
    /// clause is never true — everything meets everything — and this is exactly
    /// the test it was before domains existed.
    fn is_final(&self, state: &CandidateState) -> bool {
        self.heads.iter().enumerate().all(|(index, head)| {
            head.is_none()
                || state.seen_streams.contains(&index)
                || !self.may_still_name(index, state)
        })
    }

    /// Whether stream `index` may still name the candidate `state` describes.
    ///
    /// # This is the licence, and it is spelled once
    ///
    /// [`Self::is_final`], [`Self::upper_bound`] and [`Self::observe_exclusions`]
    /// ask one question — may this stream still add to this candidate *in this
    /// read* — and the answer must be the same in all of them or the
    /// certification argument describes a different read from the one that was
    /// performed. So they ask it here rather than each deciding for itself.
    /// [`Self::score_interval`] asks it too, through
    /// [`Self::may_have_withheld`], which is this predicate narrowed in exactly
    /// one case — an exclusion from an index attested short — because the
    /// interval bounds the score the corpus would have assigned rather than the
    /// one this read did, and that case is where the two part.
    ///
    /// # Why this is not [`Self::could_name`], which it currently only calls
    ///
    /// The same predicate is read for a second, opposite purpose: `pull` uses
    /// [`Self::could_name`] to refuse a stream that names a candidate its own
    /// declaration put out of reach
    /// ([`ProtocolError::OutsideDeclaredDomain`](crate::ProtocolError::OutsideDeclaredDomain)).
    /// That is enforcement of a promise, not a licence to skip waiting, and the
    /// two must not be merged even though they agree today. A licence may grow
    /// on evidence the declaration never carried — an observation about one
    /// candidate rather than a promise about a whole block — and such evidence
    /// retires a stream's claim without making a row that arrives anyway a
    /// *domain* violation. Folding the two would report a stream that
    /// contradicted an observation as having broken its declaration, which
    /// blames the wrong promise and names the wrong witness.
    ///
    /// # The two halves, and why they are not the same fact
    ///
    /// The declarative half is [`Self::could_name`]: a promise about whole
    /// blocks, made once at registration, true of every candidate in them. The
    /// observational half is [`CandidateState::excluded`]: an answer about *this
    /// one candidate*, measured against the producer's own index when the
    /// consumer asked. A candidate can be inside every declared block and still
    /// be one the producer will never name, which is exactly the configuration
    /// the declarative half cannot settle — two producers over one block whose
    /// results do not overlap — and exactly the one the observational half does.
    ///
    /// Both retire a stream's claim on this candidate and neither is stronger:
    /// the licence is the conjunction, and a stream that fails either has
    /// nothing left to add here.
    fn may_still_name(&self, index: usize, state: &CandidateState) -> bool {
        self.could_name(index, &state.seen_streams) && !state.excluded.contains(&index)
    }

    /// Whether stream `index` may have withheld something from the *true* score
    /// of the candidate `state` describes — the licence
    /// [`Self::score_interval`] charges a deficit under.
    ///
    /// # Why this is not [`Self::may_still_name`]
    ///
    /// The two ask about different scores. [`Self::may_still_name`] asks about
    /// the score *this read* will assign: may the stream still hand this
    /// candidate a row. [`Self::is_final`] and [`Self::upper_bound`] ask that,
    /// and an `Excluded` answers it for every producer that gives one — the
    /// stream said it will not name the candidate, and a row that arrives anyway
    /// is refused as [`ProtocolError::ExclusionContradicted`]. The interval asks
    /// about the score the *corpus* would have assigned, and there the two
    /// halves of a degradation answer an `Excluded` differently:
    ///
    /// * **A lossy search over a whole index.** The rows it can miss are rows
    ///   the index holds. A membership answer — "I hold no entry for it" — is a
    ///   fact about that index, so it settles the candidate for every search
    ///   over it, lossy or exhaustive, and the rank-one residual is discharged.
    ///   (A *search* basis from a lossy search is refused in [`Self::new`]; it
    ///   never reaches here.)
    /// * **An index attested short.** The documents it is missing are documents
    ///   it does not hold, and "I hold no entry for it" is exactly what each of
    ///   them would say. The answer is true and silent about the one thing the
    ///   residual stands for, so the residual stays charged — whatever the basis,
    ///   because a complete search over a short index is short by the same
    ///   documents.
    ///
    /// The declarative half ([`Self::could_name`]) discharges in both cases: a
    /// domain is a promise about which blocks the producer's corpus reaches, not
    /// about which of its documents are loaded, so a candidate outside it is
    /// outside every document the producer could be missing.
    ///
    /// Where no stream attested a short index this is exactly
    /// [`Self::may_still_name`].
    fn may_have_withheld(&self, index: usize, state: &CandidateState) -> bool {
        self.could_name(index, &state.seen_streams)
            && (!state.excluded.contains(&index) || self.is_attested_short(index))
    }

    /// Ask the streams that are blocking finality whether they will ever name
    /// the candidates they are blocking.
    ///
    /// This is the one place [`CandidateState::excluded`] is written, and it runs
    /// once per pass of [`Self::next`]'s loop, between the threshold and the
    /// certification pass.
    ///
    /// # The three filters, and why each one is the honest place to stop
    ///
    /// * **A fusion nobody declared a basis in is not walked at all.** One bool
    ///   test, decided in [`Self::new`], and the frontier is never touched — so
    ///   an ordinary fusion pays exactly that for a mechanism it does not use.
    /// * **A candidate that is already final is not asked.** There is nothing
    ///   left for an answer to change: it is going to be compared against the
    ///   threshold on this very pass.
    /// * **A candidate that cannot win is not asked.** `U(x) <= T` says every
    ///   stream that could still add to `x` cannot lift it past what an unseen
    ///   item could score, so `x` is not going to be emitted before the streams
    ///   move — and when they move, its ceiling moves with them and it is asked
    ///   then. That is what makes the budget a *derivation* rather than a
    ///   configured cap: nothing here has a number a caller could tune, and the
    ///   set of candidates worth a lookup is exactly the set the threshold
    ///   already describes.
    ///
    /// Within a candidate that survives all three, the streams asked are the ones
    /// actually blocking it: open, not yet a namer, still licensed to name it,
    /// and not already asked. The last of those is what bounds the whole phase —
    /// one (candidate, stream) pair costs at most one lookup for the entire read,
    /// so the budget is the frontier's width times the strata, never the number
    /// of passes.
    ///
    /// # Why the asking is a second pass over a collected list
    ///
    /// Because the question is asked of a stream at `&mut` and decided from the
    /// frontier at `&`, and doing both inside one walk would mean holding the
    /// frontier borrowed across an `await`. The list is therefore built first,
    /// the borrow released, and every answer recorded afterwards. Nothing else
    /// runs in between: no row is pulled and no candidate is emitted, so a pair
    /// selected on the evidence of this pass is still selected on the same
    /// evidence when its answer comes back.
    ///
    /// # Errors
    ///
    /// Whatever the producer's lookup refuses with, propagated
    /// ([`ProtocolError::ExclusionLookupFailed`] and its neighbours), and
    /// [`ProtocolError::OutsideDeclaredDomain`] for a verdict that contradicts
    /// the producer's own domain declaration. A failure is never read as
    /// [`ExclusionVerdict::Possible`]: the whole request fails, because a
    /// lookup that silently stopped working is indistinguishable from a corpus
    /// whose producers overlap, and nothing downstream could tell them apart.
    async fn observe_exclusions(&mut self) -> Result<(), FusionError> {
        if !self.exclusion_declared {
            return Ok(());
        }
        // Built at `&self`, over facts this pass has already settled.
        let mut visits = 0;
        let wanted = self.wanted_exclusions(&mut visits);
        self.selection_visits += visits;
        for (id, index) in wanted? {
            // Re-read at the moment of asking rather than trusting the selection
            // pass. An earlier answer in this very loop can have settled the
            // candidate — two streams blocking it, the first of them excluding it
            // — and a lookup for a candidate nothing is waiting on is the one
            // thing the budget above exists to prevent. Cheap, and it makes "a
            // candidate that cannot win is never looked up" true when the ask
            // happens rather than only when it was chosen.
            let Some(state) = self.frontier.get(&id) else {
                continue;
            };
            if self.is_final(state) || !self.may_still_name(index, state) {
                continue;
            }
            let verdict = {
                let (_, stream) = &mut self.streams[index];
                stream.exclusion(&id).await
            }?;
            // Validated before anything is written, so a refused verdict leaves
            // the frontier exactly as it found it — the discipline every other
            // refusal in this engine keeps.
            self.check_verdict_against_declaration(index, &id, verdict)?;
            self.check_callback_ordering(index)?;
            // The signature the candidate is filed under before the answer is
            // recorded, so it can be re-filed under the one the answer leaves.
            let before = self
                .frontier
                .get(&id)
                .map(|state| self.signature(state))
                .transpose()?;
            let Some(state) = self.frontier.get_mut(&id) else {
                // Unreachable on this pass: nothing between the collection above
                // and here removes a frontier entry. Answered as a no-op rather
                // than an assertion, because the honest thing to do with an
                // answer about a candidate nobody is waiting for is to drop it.
                continue;
            };
            state.asked.insert(index)?;
            if verdict == ExclusionVerdict::Excluded {
                state.excluded.insert(index)?;
            }
            self.exclusion_lookups[index] += 1;
            if let Some(before) = before {
                self.refile(&id, &before)?;
            }
        }
        Ok(())
    }

    /// The (candidate, stream) pairs [`Self::observe_exclusions`] will ask
    /// about on this pass, in frontier order and then stream order.
    ///
    /// Exactly the pairs a walk of the whole frontier selects — not final,
    /// `U(x) > T`, and the stream open, not yet a namer, still licensed, basis
    /// declared, not yet asked — read off [`SelectionIndex`] instead. A group
    /// whose `pending` streams are all closed is skipped whole; within a group
    /// that has one open, members are read best score first and the read stops
    /// at the first whose `U(x)` does not clear `T`, because every member of a
    /// group adds the same heads and the rest can only score lower. What is read
    /// is therefore what is asked, plus one key per group, and a pair once asked
    /// leaves `pending` for good.
    ///
    /// The order is re-established by sorting the (small) selection, because
    /// the lookups are calls into producers and the order they arrive in is
    /// something a producer can observe.
    ///
    /// # Errors
    ///
    /// [`FusionError::Overflow`] exactly when the walk it replaces would have
    /// refused: that walk computed `U(x)` for every candidate that is not final,
    /// and since every contribution is non-negative, some member of a group
    /// overflows precisely when its best-scoring member does.
    fn wanted_exclusions(
        &self,
        visits: &mut u64,
    ) -> Result<purrdf_sparql_eval::AdmittedVec<(CandidateId, usize)>, FusionError> {
        let open = self.open_streams()?;
        let mut wanted = purrdf_sparql_eval::AdmittedVec::new(&self.workspace);
        for (signature, members) in &self.selection.groups {
            *visits += 1;
            if !signature.reach.intersects(&open) {
                continue;
            }
            let heads = self.heads_within(&signature.reach)?;
            let Some(first) = members.first_key_value().map(|(key, ())| key) else {
                continue;
            };
            first
                .score
                .checked_add(heads)
                .map_err(|_| FusionError::Overflow)?;
            if !signature.pending.intersects(&open) {
                continue;
            }
            for member in members.keys() {
                *visits += 1;
                let reach = member
                    .score
                    .checked_add(heads)
                    .map_err(|_| FusionError::Overflow)?;
                if !self.clears_unseen(member.keys.as_deref(), reach, &member.id)? {
                    break;
                }
                for index in 0..self.streams.len() {
                    if signature.pending.contains(index) && open.contains(index) {
                        wanted.push((member.id.clone(), index))?;
                    }
                }
            }
        }
        wanted.as_mut_slice().sort_unstable();
        Ok(wanted)
    }

    /// Hold one exclusion verdict against the declaration its producer made at
    /// registration.
    ///
    /// The [`ProtocolError::ContributionMismatch`] pattern, applied to the one
    /// operand pair that exists here: the verdict, and the blocks this producer
    /// promised it could reach. Both are read, compared exactly, and a
    /// disagreement refuses the fusion naming both sides. Nothing is repaired
    /// and nothing is mutated before the refusal.
    ///
    /// # What can actually disagree
    ///
    /// [`ExclusionVerdict::Excluded`] can contradict nothing here — a producer
    /// narrowing its own reach below what it promised is a producer keeping its
    /// promise. The contradiction it *can* commit is committed later, by a row,
    /// and is refused in [`Self::pull`] as
    /// [`ProtocolError::ExclusionContradicted`].
    ///
    /// [`ExclusionVerdict::Possible`] is the claim that can be false on
    /// arrival, and it is false in two ways. The producer's declared domains may
    /// not meet `Dom(x)` at all — a promise it already broke by answering rather
    /// than by emitting. Or the candidate may already be **placed**, by some
    /// row, in a block this producer's [`CandidateDomains::Within`] does not
    /// admit — which is stronger evidence than the declarations alone carry,
    /// because a placement is a fact about the candidate that an unrestricted
    /// namer can establish and no intersection of declarations would reveal.
    /// Either way the producer has said it might name a candidate it promised
    /// never to name, so it is the domain family that refuses it.
    fn check_verdict_against_declaration(
        &self,
        index: usize,
        id: &CandidateId,
        verdict: ExclusionVerdict,
    ) -> Result<(), FusionError> {
        if verdict != ExclusionVerdict::Possible {
            return Ok(());
        }
        let Some(state) = self.frontier.get(id) else {
            return Ok(());
        };
        let declared_reach = self.could_name(index, &state.seen_streams);
        let placed_reach = state.block.as_deref().is_none_or(|witness| {
            matches!(&self.domains[index], CandidateDomains::Unrestricted)
                || self.domains[index].admits(&witness.block)
        });
        if declared_reach && placed_reach {
            return Ok(());
        }
        let named_by = self.domain_witness(&state.seen_streams, index);
        Err(ProtocolError::OutsideDeclaredDomain {
            item: id.as_str().to_owned(),
            stratum: self.streams[index].0.as_str().to_owned(),
            named_by,
        }
        .into())
    }

    /// Whether stream `index` could still name a candidate that the streams in
    /// `named_by` have already named.
    ///
    /// This is `domains[index] ∩ Dom(x) ≠ ∅`, computed without building
    /// `Dom(x)`. `Dom(x)` is the intersection of the declarations of the
    /// streams in `named_by`, so a block both sides admit is exactly a block
    /// this stream declares that *every* namer also declares — which is the
    /// loop below, and which allocates nothing. A stream that declared
    /// [`CandidateDomains::Unrestricted`] may name anything and is always a
    /// yes; a candidate named only by `Unrestricted` streams constrains
    /// nothing and every stream is a yes for it, which is why a fusion with no
    /// declarations anywhere behaves exactly as it did before they existed.
    ///
    /// `named_by` is never empty where this is called from — a candidate is in
    /// the frontier, or in `emitted`, only because some stream put it there —
    /// and on an empty set the answer is `true` for every stream, which is the
    /// right answer anyway: nothing has been declared about a candidate nobody
    /// has named.
    fn could_name(&self, index: usize, named_by: &AdmittedOrderedSet<usize>) -> bool {
        match &self.domains[index] {
            CandidateDomains::Unrestricted => true,
            CandidateDomains::Within(tags) => tags.iter().any(|tag| {
                named_by
                    .iter()
                    .all(|namer| self.domains[*namer].admits(tag))
            }),
        }
    }

    /// Where `x`'s true score lies, given what its producers declared.
    ///
    /// Reads the same three terms [`Self::upper_bound`] reads — which streams
    /// named `x`, which of the rest could still name it under `Dom(x)`, and what
    /// each is currently offering — and computes no new ones. It decides
    /// nothing: the certified order, the threshold and the top-k bound are all
    /// settled before this is called, and calling it cannot change them.
    ///
    /// # The two terms, and why one of them is not obvious
    ///
    /// The deficit is the familiar direction: a stratum that has not named `x`
    /// and could still do so may yet add to its score. The inflation is the
    /// direction a one-sided reading misses, and it exists because
    /// reciprocal-rank fusion scores by **rank** alone. When a lossy stratum
    /// deletes and renumbers ordinal rows, later candidates can receive better
    /// ranks and larger contributions. Faithful shared-rank producers may retain
    /// their original ranks; the same conservative bounds still apply. For a candidate a lossy
    /// stratum *did* name, that stratum's whole contribution is suspect: the
    /// true rank is at least the emitted one, so the true contribution lies in
    /// `[0, emitted]`.
    ///
    /// # The refusal is propagated, never rendered as a zero bound
    ///
    /// Reporting `RawScore::ZERO` where the arithmetic gave out would say "nothing
    /// was withheld" at exactly the moment nothing is known — a bound on the
    /// read silently becoming a value, which is the fault this whole protocol
    /// exists to remove.
    fn score_interval(&self, state: &CandidateState) -> Result<ScoreInterval, FusionError> {
        // A perturbed order breaks the inequality every term below rests on, so
        // it is checked first and short-circuits: there is no number to report.
        let mut perturbed = AdmittedOrderedSet::new(&self.workspace);
        for &index in state.seen_streams.iter() {
            if self.fidelities[index].order_is_unbounded() {
                perturbed.insert(self.streams[index].0.clone_admitted(&self.workspace)?)?;
            }
        }
        if !perturbed.is_empty() {
            let perturbed =
                purrdf_sparql_eval::SharedWorkspace::new_admitted(perturbed, &self.workspace)?;
            return Ok(ScoreInterval::Unbounded { perturbed });
        }

        let mut deficit = RawScore::ZERO;
        for index in 0..self.streams.len() {
            if state.seen_streams.contains(&index) {
                continue;
            }
            // A stream that provably cannot name `x` in the whole corpus withheld
            // nothing from it, so charging it would bound the answer by a
            // contribution that was never possible. That is `may_still_name`
            // with one narrowing, spelled in `may_have_withheld`: an exclusion
            // from an attested-short index does not discharge the charge.
            if !self.may_have_withheld(index, state) {
                continue;
            }
            let residual = if self.is_degraded(index) {
                // A row this stream never found could have been due at any
                // rank, including the first, so the rank-one contribution is
                // the supremum of what it could have held back. This is charged
                // whether or not the stream is still open: an exhausted lossy
                // stream has stopped offering rows and has not stopped having
                // missed them.
                self.rank_one_contribution(index)?
            } else if let Some(head) = self.heads[index].as_ref() {
                // An exhaustive stream withholds only what it has not yet
                // offered, and its head is the most that can now be.
                head.contribution
            } else {
                // Exhaustive, closed, and it never named `x`. It owes nothing.
                RawScore::ZERO
            };
            deficit = deficit
                .checked_add(residual)
                .map_err(|_| FusionError::Overflow)?;
        }

        let mut inflation = RawScore::ZERO;
        // Skipped whole where nothing declared a shortfall: every summand would
        // be a contribution from a stream that promised to have missed nothing,
        // so the loop could only accumulate zero. The table it reads to decide
        // that does not exist for such a fusion, which is the same fact stated
        // in storage.
        if let Some(degradation) = self.degradation.as_ref() {
            for (stratum, _, contribution) in &state.contributions {
                let Some(index) = degradation.index_of(stratum) else {
                    continue;
                };
                if degradation.degraded[index] {
                    inflation = inflation
                        .checked_add(*contribution)
                        .map_err(|_| FusionError::Overflow)?;
                }
            }
        }

        Ok(ScoreInterval::Bounded {
            deficit: deficit.scaled(self.profile.precision()),
            inflation: inflation.scaled(self.profile.precision()),
        })
    }

    /// Whether stream `index` may have failed to name a row that was due: it
    /// declared a lossy search, or the index behind it attested it was short.
    ///
    /// The two arrive by different routes and have opposite remedies, and they
    /// stay separately *reported* for that reason — but their effect on a score
    /// is identical, so the bound reads them together.
    ///
    /// Both inputs are pinned before the first pull, so the answer is decided
    /// once in [`Self::new`] and read here. See [`Degradation::degraded`]; a
    /// fusion none of whose streams declared a shortfall holds no table at all,
    /// and the honest answer for every index of it is `false`.
    fn is_degraded(&self, index: usize) -> bool {
        self.degradation
            .as_ref()
            .is_some_and(|degradation| degradation.degraded[index])
    }

    /// Whether the index behind stream `index` attested it was short.
    ///
    /// The half of [`Self::is_degraded`] an exclusion lookup cannot discharge;
    /// see [`Degradation::short`] and [`Self::may_have_withheld`]. Decided in
    /// [`Self::new`] and read here, like its neighbour.
    fn is_attested_short(&self, index: usize) -> bool {
        self.degradation
            .as_ref()
            .is_some_and(|degradation| degradation.short[index])
    }

    /// The contribution stream `index` would award a rank-one row.
    ///
    /// Read from the profile rather than from any row, because the row in
    /// question is precisely one that never arrived — which is also why it is
    /// invariant for the whole fusion and is precomputed in [`Self::new`].
    ///
    /// # Errors
    ///
    /// Whatever [`contribution_under`](crate::contribution_under) refuses under
    /// this profile's decay rule at rank one. The refusal is raised *here*, on
    /// the call that asked, rather than being cached at construction: the
    /// precomputed table records only that the arithmetic gave out, and this
    /// re-derives the error so that a caller sees the same variant, from the
    /// same operands, at the same point in the read as it always has.
    fn rank_one_contribution(&self, index: usize) -> Result<RawScore, FusionError> {
        self.degradation
            .as_ref()
            .and_then(|degradation| degradation.rank_one[index])
            .map_or_else(
                || Self::rank_one_under(&self.profile, &self.streams[index].0),
                Ok,
            )
    }

    /// The contribution `profile` awards a rank-one row of `stratum`.
    ///
    /// Free of `self` so [`Self::new`] can fill the precomputed table with the
    /// very function [`Self::rank_one_contribution`] falls back to, leaving one
    /// definition of the value and one definition of its refusal.
    fn rank_one_under(profile: &FusionProfile, stratum: &Iri) -> Result<RawScore, FusionError> {
        let Some(weight) = profile.weight(stratum) else {
            // A stratum the profile does not weight contributes nothing to any
            // score, so it can withhold nothing either.
            return Ok(RawScore::ZERO);
        };
        crate::reciprocal_rank::contribution_under(profile.decay(), weight, 1)
            .map(|score| RawScore::from_raw(score.into_raw()))
    }

    /// `U(x)`: `L(x)` plus the current head of every stream that could still
    /// contribute to `x` — open, unseen, and declared over a domain `Dom(x)`
    /// meets.
    ///
    /// This is a *comparison* quantity — the most `x` could still become — and
    /// is asked nothing else. Whether `x` is done is [`Self::is_final`]'s
    /// question, and a sum cannot answer it.
    ///
    /// The domain clause is the same licence [`Self::is_final`] takes, and it
    /// must be taken in both or neither: a stream that cannot name `x` adds
    /// nothing to what `x` can become, so counting its head here would inflate
    /// `U(x)` with a contribution that will never arrive and would keep `x`
    /// blocking rivals it cannot actually beat. Where every stream declares
    /// [`CandidateDomains::Unrestricted`] this is the sum it always was.
    fn upper_bound(&self, state: &CandidateState) -> Result<RawScore, FusionError> {
        let mut bound = state.lower_bound;
        for (index, head) in self.heads.iter().enumerate() {
            if state.seen_streams.contains(&index) {
                continue;
            }
            if !self.may_still_name(index, state) {
                continue;
            }
            if let Some(head) = head {
                bound = bound
                    .checked_add(head.contribution)
                    .map_err(|_| FusionError::Overflow)?;
            }
        }
        Ok(bound)
    }

    /// Whether candidate `left` should be emitted before candidate `right`.
    ///
    /// The declared total tie-break: score descending, then best rank ascending,
    /// then canonical term byte order ascending.
    fn is_better(
        left_id: &CandidateId,
        left: &CandidateState,
        right_id: &CandidateId,
        right: &CandidateState,
    ) -> bool {
        rank_order(
            &RankProbe {
                keys: left.keys.as_deref(),
                score: left.lower_bound,
                best_rank: left.best_rank(),
                term: left_id.as_str(),
            },
            &RankProbe {
                keys: right.keys.as_deref(),
                score: right.lower_bound,
                best_rank: right.best_rank(),
                term: right_id.as_str(),
            },
        )
        .is_lt()
    }

    /// Whether `other` could still be ordered ahead of the finalized `state`.
    ///
    /// `state` is known final ([`Self::is_final`]), so the question is only what
    /// `other` can still become. Three cases, and only the third is subtle:
    ///
    /// * `U(other) > L(state)` — `other` may still outscore it. Blocked.
    /// * `U(other) < L(state)` — `other` can never catch it. Free.
    /// * `U(other) == L(state)` — `other` can at most tie. If `other` is itself
    ///   final its tie-break keys are settled, so the declared total order
    ///   decides and exactly one of the pair goes first. If `other` is not yet
    ///   final its best rank can still improve — a later stream may report it at
    ///   a better rank — so it could win a tie it cannot yet be compared on, and
    ///   the conservative answer is to wait.
    ///
    /// "Is `other` itself final" is the structural test, for the same reason the
    /// emission gate uses it: a stream still able to name `other` at a better
    /// rank is exactly the stream that would change the tie-break, and a zero
    /// contribution hides it from `U(other)` while changing the rank all the
    /// same.
    ///
    /// The third case is what keeps the frontier bounded: without it a pair of
    /// finalized, exactly-tied candidates blocks on itself forever.
    fn outranks(
        &self,
        other_id: &CandidateId,
        other: &CandidateState,
        id: &CandidateId,
        state: &CandidateState,
    ) -> Result<bool, FusionError> {
        let other_upper = self.upper_bound(other)?;
        Ok(rank_order(
            &RankProbe {
                keys: other.keys.as_deref(),
                score: other_upper,
                best_rank: if self.is_final(other) {
                    other.best_rank()
                } else {
                    0
                },
                term: other_id.as_str(),
            },
            &RankProbe {
                keys: state.keys.as_deref(),
                score: state.lower_bound,
                best_rank: state.best_rank(),
                term: id.as_str(),
            },
        )
        .is_lt())
    }

    /// The best candidate that is safe to emit, if any.
    ///
    /// A candidate is emittable when its score is final ([`Self::is_final`]), it
    /// is above the threshold, and no other candidate could still be ordered
    /// ahead of it. Once every stream is exhausted the threshold is zero and all
    /// remaining candidates are ordered by the declared tie-break instead.
    ///
    /// # Ties are broken here, not only among the already-emittable
    ///
    /// "Could be ordered ahead of it" is the declared total order — score, then
    /// best rank, then canonical term bytes — and not score alone. A rival whose
    /// upper bound merely *equals* this candidate's final score cannot outscore
    /// it; it can at most tie, and a tie is what the tie-break exists to settle.
    ///
    /// Comparing scores alone would make two candidates with exactly equal final
    /// scores each dominate the other, so neither would ever be emittable and
    /// fusion would pull every stream to exhaustion before the exhausted branch
    /// below could order them. That is not a corner case: reciprocal-rank fusion
    /// over strata that disagree symmetrically produces exact ties routinely —
    /// one candidate at ranks 1 and 2, another at 2 and 1, sum to the same value
    /// — and the cost is the bounded frontier this type exists to provide.
    ///
    /// # Only one candidate can ever be the answer
    ///
    /// A final candidate's `U` is its `L`: every stream that could still add to
    /// it is closed. So a final rival outranks a final candidate exactly when it
    /// comes first in the declared order ([`Self::outranks`]'s equal case, and
    /// its strict cases, collapse to [`Self::is_better`]). The best final
    /// candidate `x*` therefore dominates every other final one, and is itself
    /// dominated only by a candidate that is **not** final with `U(y) >= L(x*)`
    /// — [`Self::outranks`] waits on an unfinished rival that can reach a tie.
    /// The answer is `x*` when it clears the threshold and no unfinished `U`
    /// reaches it, and nothing otherwise: the same answer the pairwise
    /// definition gives, asked as two extremes.
    ///
    /// Both extremes are read off [`SelectionIndex`], one key per group, so a
    /// pass costs the number of groups and not the frontier's width. A walk of
    /// the frontier on every pass is what this replaces, and it is quadratic in
    /// exactly the configuration it cannot avoid: a plateau of equal
    /// contributions, where no final candidate clears the threshold and the
    /// frontier grows by one candidate per pull until the plateau ends.
    ///
    /// # The one case answered by the walk
    ///
    /// Where some unfinished candidate's `U` leaves the fixed-point range, the
    /// pairwise walk ([`Self::select_emittable_by_scan`]) answers instead,
    /// because whether it refuses depends on the order it meets that candidate
    /// in, and that order is part of the answer. Every contribution is at most
    /// half its stratum's weight and a profile's ceiling must fit, so the range
    /// is only left by a hand-built stream set that repeats a stratum at weights
    /// near its top.
    fn select_emittable(&self, visits: &mut u64) -> Result<Option<CandidateId>, FusionError> {
        if self.frontier.is_empty() {
            return Ok(None);
        }
        let open = self.open_streams()?;
        let mut best: Option<&RankKey> = None;
        for (signature, members) in &self.selection.groups {
            *visits += 1;
            if signature.reach.intersects(&open) {
                continue;
            }
            if let Some(first) = members.first_key_value().map(|(key, ())| key)
                && best.is_none_or(|incumbent| first < incumbent)
            {
                best = Some(first);
            }
        }
        let Some(best) = best else {
            return Ok(None);
        };
        if !self.clears_unseen(best.keys.as_deref(), best.score, &best.id)? {
            return Ok(None);
        }
        // A dominating group settles selection only after every remaining bound
        // is representable. Overflow lets the walk decide whether domination
        // precedes the refusal in frontier order.
        let mut dominated = false;
        for (signature, members) in &self.selection.groups {
            *visits += 1;
            if !signature.reach.intersects(&open) {
                continue;
            }
            let Some(first) = members.first_key_value().map(|(key, ())| key) else {
                continue;
            };
            let reach = self.heads_within(&signature.reach).and_then(|heads| {
                first
                    .score
                    .checked_add(heads)
                    .map_err(|_| FusionError::Overflow)
            });
            let Ok(reach) = reach else {
                return self.select_emittable_by_scan(visits);
            };
            let optimistic = RankProbe {
                keys: first.keys.as_deref(),
                score: reach,
                best_rank: 0,
                term: first.id.as_str(),
            };
            if rank_order(&optimistic, best).is_lt() {
                dominated = true;
            }
        }
        Ok((!dominated).then(|| best.id.clone()))
    }

    /// [`Self::select_emittable`] by its pairwise definition: every final
    /// candidate above the threshold, checked against every rival with
    /// [`Self::outranks`], the survivors ordered by [`Self::is_better`].
    ///
    /// Quadratic in the frontier on every pass, and kept for the one case whose
    /// answer is the order of this walk: an unfinished rival whose `U` leaves the
    /// fixed-point range, which this refuses or not according to whether it
    /// meets that rival before a dominating one. See
    /// [`Self::select_emittable`].
    fn select_emittable_by_scan(
        &self,
        visits: &mut u64,
    ) -> Result<Option<CandidateId>, FusionError> {
        if self.frontier.is_empty() {
            return Ok(None);
        }
        let mut best: Option<CandidateId> = None;
        for (id, state) in &self.frontier {
            *visits += 1;
            if !self.is_final(state) {
                continue;
            }
            if !self.clears_unseen(state.keys.as_deref(), state.lower_bound, id)? {
                continue;
            }
            let mut dominated = false;
            for (other_id, other) in &self.frontier {
                *visits += 1;
                if other_id == id {
                    continue;
                }
                if self.outranks(other_id, other, id, state)? {
                    dominated = true;
                    break;
                }
            }
            if dominated {
                continue;
            }
            match &best {
                None => best = Some(id.clone()),
                Some(best_id) => {
                    let best_state = self
                        .frontier
                        .get(best_id)
                        .ok_or_else(|| Self::unfiled(best_id))?;
                    if Self::is_better(id, state, best_id, best_state) {
                        best = Some(id.clone());
                    }
                }
            }
        }
        Ok(best)
    }

    /// Whether any final frontier candidate scores exactly `score`.
    ///
    /// The question [`Self::next`] asks of the rivals a just-emitted row left
    /// behind. A final candidate's group is one whose `reach` meets no open
    /// stream, and within a group the first key at or after `score` is the
    /// best-placed one scoring at most `score`, so one ordered lookup per final
    /// group answers it.
    fn has_final_rival_at(
        &self,
        score: RawScore,
        keys: Option<&crate::CandidateKeys>,
        visits: &mut u64,
    ) -> Result<bool, FusionError> {
        let open = self.open_streams()?;
        let probe = RankProbe {
            keys,
            score,
            best_rank: 0,
            term: "",
        };
        let from: &dyn RankOrder = &probe;
        Ok(self.selection.groups.iter().any(|(signature, members)| {
            *visits += 1;
            !signature.reach.intersects(&open)
                && members
                    .range::<dyn RankOrder, _>((Bound::Included(from), Bound::Unbounded))
                    .next()
                    .is_some_and(|(rival, ())| {
                        rival.score == score
                            && rival.keys.as_deref().map(|keys| keys.leading.as_slice())
                                == keys.map(|keys| keys.leading.as_slice())
                    })
        }))
    }

    /// The streams whose head is still open.
    fn open_streams(&self) -> Result<StreamSet, FusionError> {
        let mut open = StreamSet::empty(self.streams.len(), &self.workspace)?;
        for (index, head) in self.heads.iter().enumerate() {
            if head.is_some() {
                open.insert(index);
            }
        }
        Ok(open)
    }

    /// The summed contribution of the open heads of the streams in `reach`:
    /// what [`Self::upper_bound`] adds to `L(x)` for a candidate whose
    /// signature's `reach` this is, summed in the same stream order.
    fn heads_within(&self, reach: &StreamSet) -> Result<RawScore, FusionError> {
        let mut sum = RawScore::ZERO;
        for (index, head) in self.heads.iter().enumerate() {
            if !reach.contains(index) {
                continue;
            }
            if let Some(head) = head {
                sum = sum
                    .checked_add(head.contribution)
                    .map_err(|_| FusionError::Overflow)?;
            }
        }
        Ok(sum)
    }

    /// The [`Signature`] `state` is filed under: which streams it still waits
    /// on, and which of those may still be asked about it.
    ///
    /// Spelled with [`Self::may_still_name`], the one licence
    /// [`Self::is_final`] and [`Self::upper_bound`] ask, so the index and the
    /// definitions it replaces cannot disagree about a candidate.
    fn signature(&self, state: &CandidateState) -> Result<Signature, FusionError> {
        let width = self.streams.len();
        let mut reach = StreamSet::empty(width, &self.workspace)?;
        let mut pending = StreamSet::empty(width, &self.workspace)?;
        for index in 0..width {
            if state.seen_streams.contains(&index) || !self.may_still_name(index, state) {
                continue;
            }
            reach.insert(index);
            if self.exclusion_bases[index].is_declared() && !state.asked.contains(&index) {
                pending.insert(index);
            }
        }
        Ok(Signature { reach, pending })
    }

    /// The refusal for an index that has lost track of a frontier candidate.
    ///
    /// Unreachable: every frontier write files its candidate in the same call.
    /// Answered as the engine-invariant error the frontier's own vanished
    /// candidate is, rather than by a panic.
    fn unfiled(id: &CandidateId) -> FusionError {
        crate::ProfileRefusal::CandidateUnindexed { item: id.clone() }.into()
    }

    /// Take the candidate `state` describes out of [`SelectionIndex`], as it
    /// leaves the frontier.
    fn unfile(&mut self, id: &CandidateId, state: &CandidateState) -> Result<(), FusionError> {
        let signature = self.signature(state)?;
        let probe = RankProbe {
            keys: state.keys.as_deref(),
            score: state.lower_bound,
            best_rank: state.best_rank(),
            term: id.as_str(),
        };
        self.selection
            .take(&signature, &probe)
            .map(drop)
            .ok_or_else(|| Self::unfiled(id))
    }

    /// Re-file `id`, filed under `before`, under the signature its state now
    /// has. Its score and best rank are unchanged — only an answer, not a row,
    /// moved it — so its key moves between groups as it is.
    fn refile(&mut self, id: &CandidateId, before: &Signature) -> Result<(), FusionError> {
        let Some(state) = self.frontier.get(id) else {
            return Ok(());
        };
        let after = self.signature(state)?;
        if after == *before {
            return Ok(());
        }
        let probe = RankProbe {
            keys: state.keys.as_deref(),
            score: state.lower_bound,
            best_rank: state.best_rank(),
            term: id.as_str(),
        };
        let key = self
            .selection
            .take(before, &probe)
            .ok_or_else(|| Self::unfiled(id))?;
        self.selection.insert(after, key)?;
        Ok(())
    }

    /// Hold one row's block against the promise its own stream made.
    ///
    /// Two obligations, and they are not symmetric, because the declarations are
    /// not:
    ///
    /// * a [`CandidateDomains::Within`] stream owes a block on every row. It has
    ///   promised its candidates lie in named blocks, fusion has *already used*
    ///   that promise — skipping streams and bounding unseen items by a single
    ///   block — and a row that names nothing backs nothing, so the restriction
    ///   is refused as [`ProtocolError::UnbackedDomainDeclaration`] rather than
    ///   quietly read as the wider promise it did not make;
    /// * a [`CandidateDomains::Unrestricted`] stream owes nothing. It restricts
    ///   no arithmetic — its head is counted in every block's bound — so there
    ///   is no promise for a row to back, and [`RowBlock::Undeclared`] is its
    ///   honest answer. It may still name a block, and one it names is kept:
    ///   `admits` is true of every tag under that declaration, so this function
    ///   passes it through to the candidate-level check where a block is evidence
    ///   about the candidate.
    ///
    /// A row naming a block its own declaration excludes is
    /// [`ProtocolError::BlockOutsideDeclaredDomain`] — a stream contradicting
    /// itself, which needs no second stream to witness it and is therefore not
    /// [`ProtocolError::OutsideDeclaredDomain`].
    ///
    /// The item is cloned only to render a refusal. On the conforming path this
    /// function allocates nothing and touches no state.
    fn check_declared_block<I: Clone + Into<Term>>(
        &self,
        index: usize,
        block: &RowBlock,
        rank: u64,
        item: &I,
    ) -> Result<(), FusionError> {
        crate::ranked_stream::validate_declared_block(
            &self.streams[index].0,
            &self.domains[index],
            block,
            rank,
            || item.clone().into(),
        )
        .map_err(Into::into)
    }

    /// Hold one row's block against the block this candidate has already been
    /// placed in.
    ///
    /// This is where the axiom the whole declared-domain arithmetic rests on is
    /// actually checked: a [`DomainTag`] names a block of a *partition*, so a
    /// candidate lies in exactly one block, and two rows that place one candidate
    /// in two different blocks are a proof the host's tagging does not describe
    /// its corpus. The refusal names both strata and both blocks
    /// ([`ProtocolError::CandidateInTwoBlocks`]), because either producer could
    /// be the one that tagged wrongly and this layer cannot know which.
    ///
    /// Silence is not a disagreement. A row that named no block — every row of an
    /// unrestricted stream — contradicts nothing, and a candidate no row has
    /// placed yet has nothing to contradict; both are `Ok` here, and neither is
    /// upgraded into a claim.
    fn check_candidate_block(
        &self,
        item: &Term,
        index: usize,
        block: &RowBlock,
        placed: Option<&BlockWitness>,
    ) -> Result<(), FusionError> {
        crate::ranked_stream::validate_candidate_block(
            item,
            &self.streams[index].0,
            block,
            placed.map(|witness| (&self.streams[witness.stream].0, &witness.block)),
        )
        .map_err(Into::into)
    }

    /// The block some row has already placed `item` in, wherever that candidate
    /// now lives.
    ///
    /// The frontier first, then the emitted map, because those are the two states
    /// a named candidate can be in and a certified one has left the first for the
    /// second. Consulting both is what keeps the axiom from lapsing at
    /// certification: the placement a candidate was emitted under is still the
    /// placement every later row is measured against.
    fn placed_block(&self, item: &Term) -> Option<&BlockWitness> {
        self.frontier
            .get(item)
            .and_then(|state| state.block.as_deref())
            .or_else(|| {
                self.emitted
                    .get(item)
                    .and_then(|record| record.block.as_deref())
            })
    }

    /// The placement a row establishes for a candidate that had none, or `None`
    /// where there is nothing new to record.
    ///
    /// A candidate is placed once and then only compared against: the first row
    /// that names a block owns the placement, so the tag is cloned at most once
    /// per candidate rather than on every row that names it. A row that names no
    /// block records nothing, and never erases a placement another row made —
    /// silence cannot overwrite evidence.
    fn placement_for(
        index: usize,
        block: &RowBlock,
        placed: Option<&BlockWitness>,
    ) -> Option<Box<BlockWitness>> {
        match (block.tag(), placed) {
            (Some(tag), None) => Some(Box::new(BlockWitness {
                stream: index,
                block: tag.clone(),
            })),
            _ => None,
        }
    }

    /// The stratum to name as `named_by` in an
    /// [`ProtocolError::OutsideDeclaredDomain`], given the streams that already
    /// named the candidate and the stream that just did.
    ///
    /// Preference goes to a namer whose own declaration is genuinely disjoint
    /// from the offender's, because that is the pair a reader can act on: two
    /// declarations that directly contradict each other. `Dom(x)` is an
    /// intersection, so a stream can fail to meet it without being disjoint
    /// from any single namer — several narrow declarations can close a door no
    /// one of them closed alone — and in that case the first namer is reported
    /// as the witness that the narrowing began.
    ///
    /// Deterministic either way: `named_by` is an ordered set of stream
    /// indexes, and the streams are in the order the caller handed them over,
    /// so two runs of the same fusion name the same stratum.
    fn domain_witness(&self, named_by: &AdmittedOrderedSet<usize>, offender: usize) -> String {
        let disjoint = named_by
            .iter()
            .find(|namer| !self.domains[**namer].intersects(&self.domains[offender]));
        let witness = disjoint.or_else(|| named_by.iter().next());
        witness.map_or_else(
            // No namer at all cannot happen — a candidate is in the frontier or
            // the emitted map only because some stream put it there — but the
            // lookup is total and the total answer says exactly that rather
            // than panicking on a library path a caller reaches with its own
            // streams.
            || "<none>".to_owned(),
            |namer| self.streams[*namer].0.as_str().to_owned(),
        )
    }

    /// Process stream `index`'s head into the frontier, then advance it.
    ///
    /// # Errors
    ///
    /// [`FusionError::Overflow`] when the checked sum leaves the fixed-point
    /// range, [`FusionError::MaxContributionsExceeded`] when the candidate has
    /// been contributed to once more than there are strata,
    /// [`ProtocolError::DuplicateItem`] when this stream would name one
    /// candidate twice — whether the earlier occurrence is still a frontier
    /// candidate or has already been certified and emitted — and
    /// [`ProtocolError::OutsideDeclaredDomain`] when this stream names a
    /// candidate its own declaration cannot reach, from either arm below: the
    /// candidate may still be in the frontier or may already have certified, and
    /// the refusal names the stratum whose declaration put it out of reach
    /// through [`Self::domain_witness`]. [`ProtocolError::CandidateInTwoBlocks`]
    /// when this row places the candidate in a different block from the one an
    /// earlier row placed it in — the axiom the threshold rests on.
    ///
    /// # Why the placement is checked on the frontier arm and not the emitted one
    ///
    /// Because a row naming a *certified* candidate cannot reach a placement
    /// disagreement: it is refused above it, every time. Suppose stream `s` names
    /// `x` now and `x` has certified. Either `s` is in `x`'s `named_by`, in which
    /// case the duplicate arm answers — or, under
    /// [`DuplicatePolicy::Allowed`], [`Self::fetch`] discarded the row and checked
    /// its placement there, which is the one place that check is reachable for a
    /// dropped row. Or `s` is not in `named_by`, and then certification required
    /// of `s` either a `None` head (a finished stream, never pulled again) or that
    /// its declaration could not reach `Dom(x)` — and that second case is
    /// [`ProtocolError::OutsideDeclaredDomain`], raised immediately below on the
    /// same immutable declarations, which cannot have changed since. So the
    /// placement check on this arm could only ever be dead weight, and the arm
    /// says what it can actually observe instead.
    ///
    /// # Where a declared-`Unique` stream's promise is checked
    ///
    /// Here, in two places, and the pair is deliberately not one place.
    ///
    /// The first is the frontier itself, and it is free: `seen_streams` must
    /// already mean "this stream has contributed, once" at the point
    /// [`Self::is_final`] reads it, so the insert's own return value is the
    /// test and the check costs one admitted membership operation and no extra memory at
    /// all. It catches every repeat whose earlier occurrence is still
    /// un-emitted — that is, every repeat that could corrupt a candidate's
    /// score or its best rank before the caller ever sees the row.
    ///
    /// The second is `emitted`, consulted below, and it is what the first one
    /// cannot be: unconditional. A candidate is removed from the frontier the
    /// instant it certifies, so a stream naming it afterwards collides with
    /// nothing and would open a fresh candidate — **the same entity in the
    /// answer twice**, the second time scored from one stratum's late rank
    /// alone. Bounding the promise by the frontier would make the answer
    /// invariant depend on how deep the caller happened to read, and "the same
    /// entity appears twice, but only in long answers" is not a weaker
    /// guarantee than the invariant, it is the absence of one.
    ///
    /// So the promise is held for the whole fusion, and the cost is stated
    /// rather than hidden: one `emitted` entry per row **returned**. That is
    /// the unit that matters. A [`TopK`](crate::TopK)-bounded call cannot hold
    /// more entries than the answer it is building, and a caller that drains
    /// pays, per candidate, strictly less than the frontier entry the emission
    /// just released — the contribution vector and lower bound are dropped and
    /// only the stream-index set survives, moved rather than rebuilt. What a
    /// [`DuplicatePolicy::Unique`] declaration buys its way out of is untouched
    /// by this: that is the *per-stream* identity set, one per stream and
    /// growing with every row that stream emits, and no such set is built here.
    ///
    /// # The repeat is surfaced, not smoothed over
    ///
    /// The alternative — silently dropping the late repeat, as
    /// [`Self::fetch`] does for a stream that declared
    /// [`DuplicatePolicy::Allowed`] — would also keep the answer invariant, and
    /// it is the wrong answer for a `Unique` declaration. The declaration is a
    /// claim about the producer's index, and a producer that breaks it has a
    /// stream whose *ranks* can no longer be trusted either: the same entity at
    /// two ranks means one of them is wrong, and every rank below the repeat is
    /// suspect with it. Dropping the row would return a plausible answer
    /// computed from evidence the layer has just proven unreliable. Refusing
    /// names the entity and the stratum, which is what a consumer can act on.
    /// A producer that cannot make the promise declares `Allowed` instead and
    /// is de-duplicated in [`Self::fetch`], completely and at the cost the
    /// policy implies — that route is one line away and is the supported one.
    ///
    /// # Why the second arm below is an internal error and not a variant
    ///
    /// The `emitted` lookup has two outcomes, and only one of them is a
    /// producer's fault. If the record says this stream named the candidate
    /// before, the `Unique` promise is broken and
    /// [`ProtocolError::DuplicateItem`] is exactly what happened. If it says
    /// this stream did *not*, no producer has done anything wrong and the
    /// engine's own certification argument has failed — so it is reported as
    /// the invariant violation it is, in the same shape [`Self::next`] uses for
    /// a candidate that vanished from the frontier.
    ///
    /// That arm is unreachable, and here is the proof. Suppose stream `s` names
    /// `x` now, `x` has certified, and `s` is not in `x`'s `named_by`.
    /// Certification required [`Self::is_final`], which requires of *every*
    /// index either that its head was `None` or that it is in `seen_streams` —
    /// and `named_by` is precisely the `seen_streams` of that moment. So `s`'s
    /// head was `None` when `x` certified. A head is `None` only once
    /// [`Self::finish`] has recorded the stream's terminal receipt, and a
    /// finished stream is never pulled again. Therefore `s` could not name `x`
    /// now, and the hypothesis is contradictory.
    ///
    /// Note what that proof rests on: `is_final` being a *membership* test over
    /// open streams rather than the arithmetic `U(x) == L(x)` it replaced.
    /// Under the arithmetic gate a stream with a zero-valued head could be open
    /// and unseen while `x` certified, and this arm would be reachable — by a
    /// conforming producer, through a legal profile. The two guards are one
    /// argument, and weakening either re-opens the other.
    ///
    /// # The proof under declared domains
    ///
    /// [`Self::is_final`] now admits a second way for a stream to be open and
    /// unseen at certification: `s`'s declared domains did not meet `Dom(x)`.
    /// The proof extends by a case rather than breaking, because that case is
    /// refused before it can arrive here. Suppose again that `s` names `x` now,
    /// `x` has certified, and `s` is not in `named_by`. Certification required
    /// of `s` either that its head was `None` — the finished-stream case above,
    /// unchanged — or that `s`'s declaration could not reach `Dom(x)`. In the
    /// second case `s` is naming a candidate it promised never to name, and the
    /// domain gate immediately above this arm has already refused the row as
    /// [`ProtocolError::OutsideDeclaredDomain`]. Either way this arm is
    /// unreachable, and in neither way is a producer's fault reported as an
    /// engine invariant violation.
    ///
    /// That is also why `Dom(x)` is carried into the emitted record rather than
    /// dropped with the frontier entry: the gate needs the declaration the
    /// candidate certified under, and a candidate that has left the frontier no
    /// longer has one anywhere else.
    ///
    /// Under `Allowed` neither arm is reachable rather than merely unused: a
    /// repeat is dropped in [`Self::fetch`] and never becomes a head, so no
    /// second row from one stream ever reaches the frontier or this lookup.
    async fn pull(&mut self, index: usize) -> Result<(), FusionError> {
        let Some(head) = self.heads[index].take() else {
            return Ok(());
        };
        self.merge_head(index, head)?;
        self.heads[index] = self.fetch(index).await?;
        Ok(())
    }

    // Both ordinary heads and original uncertain observations accumulate here.
    // There is one contribution sum, domain/duplicate law and selection index.
    fn merge_head(&mut self, index: usize, head: Head) -> Result<(), FusionError> {
        self.validate_order_keys(index, &head.item, head.keys.as_deref())?;
        let stratum = self.streams[index].0.clone_admitted(&self.workspace)?;

        // Asked before the frontier is consulted, let alone touched, and before
        // the two profile bounds below — the same discipline the rest of this
        // function keeps: a refused row leaves every structure here exactly as
        // it found it. Ordering against the bounds is not load-bearing for
        // reachability (a certified candidate is absent from the frontier, so
        // its contribution count would restart at one and cross nothing), but
        // it is load-bearing for the diagnosis: the honest report for this row
        // is that a stream repeated an item, not that some budget was spent.
        if let Some(record) = self.emitted.get(&head.item) {
            if record.named_by.contains(&index) {
                return Err(ProtocolError::DuplicateItem {
                    item: head.item.as_str().to_owned(),
                    stratum: stratum.as_str().to_owned(),
                }
                .into());
            }
            // Ordered before the impossibility arm below, which is what keeps
            // that arm's proof true: a stream outside `Dom(x)` is one of the
            // two ways certification could have left this stream open and
            // unseen, and it is answered here as the broken declaration it is
            // rather than reported as an engine invariant violation. The
            // promise is held past the frontier for the same reason the
            // duplicate promise is: a guarantee that lapses once a row is
            // emitted is a guarantee that depends on how deep the caller read.
            if !self.could_name(index, &record.named_by) {
                let named_by = self.domain_witness(&record.named_by, index);
                return Err(ProtocolError::OutsideDeclaredDomain {
                    item: head.item.as_str().to_owned(),
                    stratum: stratum.as_str().to_owned(),
                    named_by,
                }
                .into());
            }
            // The third way certification could have left this stream open and
            // unseen, and the reason the impossibility arm below keeps its proof:
            // this stream told the fusion, about this very candidate, that it
            // would never name it, and the certification may have rested on
            // exactly that. Ordered after the domain gate and before the
            // invariant arm for the reason the domain gate is ordered before it —
            // the honest report for this row names the producer's own
            // self-contradiction, not an engine budget and not a declaration that
            // was never broken.
            if record.excluded.contains(&index) {
                return Err(ProtocolError::ExclusionContradicted {
                    item: head.item.as_str().to_owned(),
                    stratum: stratum.as_str().to_owned(),
                }
                .into());
            }
            return Err(crate::ProfileRefusal::LateContribution {
                stream: index,
                item: head.item,
            }
            .into());
        }

        // The candidate's next state is derived before the frontier is touched,
        // for two reasons. It lets the bounds be refused while `head.item` is
        // still owned here, so the frontier key is *moved* into the map rather
        // than cloned — an allocation that would otherwise be paid on every row
        // every stream emits, including the ones already in the frontier. And a
        // refused row then leaves the frontier exactly as it found it, instead
        // of a half-updated candidate no later call may read.
        //
        // The bound is read from the profile's own accessor, never recomputed,
        // so a future change to its derivation cannot drift enforcement away
        // from what the profile declares. It is the profile's stratum count, so
        // crossing it is not a budget a corpus spent — it says a stream named
        // this candidate twice, or two streams were handed the same stratum
        // tag. The profile's score ceiling needs no companion check: a
        // contribution is at most half its stratum's weight, so a sum bounded by
        // the count above is bounded by half the ceiling — see
        // [`FusionProfile::ceiling`](crate::FusionProfile::ceiling).
        let existing = self.frontier.get(&head.item);
        // The declaration is checked before anything is written, so a refused
        // row leaves the frontier exactly as it found it — the same discipline
        // the two profile bounds below keep. A candidate nobody has named yet
        // constrains nothing, so only an existing entry can contradict this
        // stream: `Dom(x)` narrows as streams name it, and a stream whose own
        // blocks it no longer meets is a stream naming a candidate it promised
        // never to name.
        if let Some(state) = existing
            && !self.could_name(index, &state.seen_streams)
        {
            let named_by = self.domain_witness(&state.seen_streams, index);
            return Err(ProtocolError::OutsideDeclaredDomain {
                item: head.item.as_str().to_owned(),
                stratum: stratum.as_str().to_owned(),
                named_by,
            }
            .into());
        }
        // The observational twin of the declaration check above, and a distinct
        // refusal because it blames a distinct promise: nothing about this
        // producer's domains has been broken, and sending its author to fix a
        // `CandidateDomains` that is perfectly correct would be naming the wrong
        // witness. What was broken is the answer this producer gave about this
        // one candidate — an answer a still-frontier candidate may already have
        // had its upper bound and its finality computed from.
        if let Some(state) = existing
            && state.excluded.contains(&index)
        {
            return Err(ProtocolError::ExclusionContradicted {
                item: head.item.as_str().to_owned(),
                stratum: stratum.as_str().to_owned(),
            }
            .into());
        }
        // The second of the two questions asked of a candidate already in the
        // frontier: the declaration check above asks whether these declarations
        // can both be true of it, and this asks whether these *rows* can. The
        // second is the axiom the threshold rests on, and it is checked before
        // anything is written so a refused row leaves the frontier exactly as it
        // found it. This is the reachable placement check for a row that becomes
        // a head; the other is in `fetch`, for the row a permissive duplicate
        // policy discards. See this function's docs for why a certified
        // candidate needs no third.
        let placed = existing.and_then(|state| state.block.as_deref());
        self.check_candidate_block(&head.item, index, &head.block, placed)?;
        // Derived while the immutable borrow is still live, so the entry below
        // needs no second lookup: at most one tag clone per candidate, and none
        // at all for a candidate already placed or a row that named no block.
        let placement = Self::placement_for(index, &head.block, placed);
        let lower_bound = existing
            .map_or(RawScore::ZERO, |state| state.lower_bound)
            .checked_add(head.contribution)
            .map_err(|_| FusionError::Overflow)?;
        let contribution_count = existing.map_or(0, |state| state.contributions.len()) + 1;
        let count = u32::try_from(contribution_count).unwrap_or(u32::MAX);
        if count > self.profile.max_contributions() {
            return Err(FusionError::MaxContributionsExceeded {
                item: head.item.as_str().to_owned(),
                count,
                max: self.profile.max_contributions(),
            });
        }
        // The last refusal, asked before anything is written so a refused row
        // leaves the frontier and its index exactly as it found them.
        //
        // The stratum is named here for the same reason it is named at the
        // post-emission site: one refusal, one meaning, and a consumer that
        // cannot tell which of the two places caught the repeat also does not
        // have to.
        if existing.is_some_and(|state| state.seen_streams.contains(&index)) {
            return Err(ProtocolError::DuplicateItem {
                item: head.item.as_str().to_owned(),
                stratum: stratum.as_str().to_owned(),
            }
            .into());
        }
        // The candidate's key in the selection index, taken out now and filed
        // again below under the state this row leaves it in. A candidate already
        // in the frontier gives back the term its key already owns, so a row
        // naming it clones nothing; a new candidate's term is cloned here, once
        // for its whole stay, because the index and the frontier each hold one.
        let indexed = match existing {
            Some(state) => {
                let signature = self.signature(state)?;
                let probe = RankProbe {
                    keys: state.keys.as_deref(),
                    score: state.lower_bound,
                    best_rank: state.best_rank(),
                    term: head.item.as_str(),
                };
                self.selection
                    .take(&signature, &probe)
                    .ok_or_else(|| Self::unfiled(&head.item))?
                    .id
            }
            None => head.item.clone(),
        };
        if let Some(state) = self.frontier.get_mut(&head.item) {
            // Reuse the original stored key and payload for repeated namers.
            state.seen_streams.insert(index)?;
            state.lower_bound = lower_bound;
            state
                .contributions
                .push((stratum, head.rank, head.contribution))?;
            if let Some(witness) = placement {
                state.block = Some(witness);
            }
        } else {
            let mut state = CandidateState::new(&self.workspace);
            state.lower_bound = lower_bound;
            state
                .contributions
                .push((stratum, head.rank, head.contribution))?;
            state.seen_streams.insert(index)?;
            state.block = placement;
            state.keys = head.keys;
            self.frontier.insert(head.item, state)?;
        }
        let state = self
            .frontier
            .get(&indexed)
            .ok_or_else(|| Self::unfiled(&indexed))?;
        let signature = self.signature(state)?;
        let scoped_key = self
            .scoped
            .as_ref()
            .map(|_| indexed.clone_admitted(&self.workspace))
            .transpose()?;
        let key = RankKey {
            keys: state.keys.clone(),
            score: state.lower_bound,
            best_rank: state.best_rank(),
            id: indexed,
        };
        self.selection.insert(signature, key)?;

        if let (Some(scoped), Some(indexed)) = (&mut self.scoped, scoped_key) {
            let evidence = scoped
                .records
                .get(&(index, indexed.clone_admitted(&self.workspace)?))
                .cloned()
                .ok_or_else(|| {
                    purrdf_sparql_eval::NativeDiagnostic::error(
                        purrdf_sparql_eval::NativeDiagnosticKind::Internal,
                        "scoped fusion head lost its original row evidence",
                        &self.workspace,
                    )
                })?;
            let evidence = match scoped.output.get(&indexed) {
                Some(previous) => scoped.owner.combine(
                    previous,
                    &evidence,
                    purrdf_core::evidence::EvidenceCombination::Conjunction,
                )?,
                None => evidence,
            };
            scoped.output.insert(indexed, evidence)?;
        }
        Ok(())
    }
}

struct ScopedFusion {
    owner: purrdf_sparql_eval::QueryEvidence,
    records: purrdf_sparql_eval::AdmittedOrderedMap<(usize, Term), purrdf_sparql_eval::RowEvidence>,
    output: purrdf_sparql_eval::AdmittedOrderedMap<Term, purrdf_sparql_eval::RowEvidence>,
}

#[cfg(test)]
mod tests {
    //! Selection read off [`SelectionIndex`] against the pairwise definition it
    //! replaces, pass by pass, and the work it does counted rather than timed.

    use crate::fixture::PRECISION_12;
    use std::collections::{BTreeMap, BTreeSet};
    use std::task::{Context, Poll, Waker};

    use crate::Score;
    use purrdf_sparql_eval::{
        CandidateDomains, DomainTag, DuplicatePolicy, ExclusionBasis, RankFidelity,
    };

    use super::{FusedRow, FusionStream, RankOrder, RankProbe};
    use crate::error::FusionError;
    use crate::fusion_profile::{DecayRule, FusionProfile};
    use crate::iri::{Iri, Term};
    use crate::ranked_stream::{
        ExclusionVerdict, ProducerReceipt, ProtocolError, RankedRow, RankedStream, RowBlock,
        StreamContract,
    };
    use crate::reciprocal_rank::contribution;

    /// The smoothing constant every fixture here fuses under.
    const K: u32 = 60;

    /// A weight of `10^-9`, at which adjacent ranks share a contribution from
    /// the first pair and every rank past 940 contributes exactly zero — the
    /// plateau regime, and past rank 940 one plateau as long as the streams.
    const COLLIDING: Score = Score::from_raw(1_000, PRECISION_12);

    #[test]
    fn native_stream_sets_match_independent_membership_and_word_order() {
        let workspace = purrdf_sparql_eval::WorkspaceCapability::resident();
        for width in [0, 1, 63, 64, 65, 127, 128, 129, 257] {
            let mut left = super::StreamSet::empty(width, &workspace).expect("left bitset");
            let mut right = super::StreamSet::empty(width, &workspace).expect("right bitset");
            let mut left_oracle = BTreeSet::new();
            let mut right_oracle = BTreeSet::new();
            let mut left_words = vec![0_u64; width.div_ceil(64)];
            let mut right_words = vec![0_u64; width.div_ceil(64)];
            for index in 0..width {
                if index % 3 == 0 {
                    left.insert(index);
                    left_oracle.insert(index);
                    left_words[index / 64] |= 1 << (index % 64);
                }
                if index % 5 == 1 {
                    right.insert(index);
                    right_oracle.insert(index);
                    right_words[index / 64] |= 1 << (index % 64);
                }
            }
            for index in 0..width {
                assert_eq!(left.contains(index), left_oracle.contains(&index));
                assert_eq!(right.contains(index), right_oracle.contains(&index));
            }
            assert_eq!(
                left.intersects(&right),
                !left_oracle.is_disjoint(&right_oracle)
            );
            assert_eq!(left.cmp(&right), left_words.cmp(&right_words));
        }
    }

    /// Poll `future` exactly once and return its output, failing the test if it
    /// pends: an assertion that the fixture streams are synchronous, not an executor.
    fn poll_once_expect_ready<F: Future>(future: F) -> F::Output {
        let mut context = Context::from_waker(Waker::noop());
        let mut future = std::pin::pin!(future);
        match future.as_mut().poll(&mut context) {
            Poll::Ready(output) => output,
            Poll::Pending => panic!("the fixture streams are synchronous and never pend"),
        }
    }

    fn stratum(index: usize) -> Iri {
        Iri::parse(&format!("http://example.org/stratum/{index}"))
            .expect("the fixture IRIs are valid")
    }

    fn block(name: &str) -> DomainTag {
        DomainTag::parse(&format!("http://example.org/block/{name}"))
            .expect("the fixture tag is valid")
    }

    /// A stream over a fixed universe, emitted in the given order.
    struct Listed {
        ordering: Option<std::sync::Arc<crate::OrderCatalog>>,
        ordering_after_settle: Option<std::sync::Arc<crate::OrderCatalog>>,
        ordering_after_exclusion: Option<std::sync::Arc<crate::OrderCatalog>>,
        key_bounds: Option<Vec<crate::LeadingBound>>,
        key_bound_after_settle: Option<crate::LeadingBound>,
        key_bound_after_exclusion: Option<crate::LeadingBound>,
        domain_override: Option<crate::LeadingBound>,
        fidelity: RankFidelity,
        items: Vec<Term>,
        holds: BTreeSet<Term>,
        emitted: usize,
        next_attempts: usize,
        native_refusal: bool,
        weight: Score,
        k: u32,
        domains: CandidateDomains,
        /// The block every row is drawn from, where the stream declared one.
        drawn_from: Option<DomainTag>,
        basis: ExclusionBasis,
    }

    impl Listed {
        fn new(items: Vec<Term>, weight: Score) -> Self {
            let holds = items.iter().cloned().collect();
            Self {
                ordering: None,
                ordering_after_settle: None,
                ordering_after_exclusion: None,
                key_bounds: None,
                key_bound_after_settle: None,
                key_bound_after_exclusion: None,
                domain_override: None,
                fidelity: RankFidelity::EXACT,
                items,
                holds,
                emitted: 0,
                next_attempts: 0,
                native_refusal: false,
                weight,
                k: K,
                domains: CandidateDomains::Unrestricted,
                drawn_from: None,
                basis: ExclusionBasis::Unavailable,
            }
        }

        /// The same stream declaring that it draws every row from block `name`.
        fn declaring(mut self, name: &str) -> Self {
            self.domains = CandidateDomains::within([block(name)]);
            self.drawn_from = Some(block(name));
            self
        }

        /// The same stream declaring the shared block and answering lookups
        /// from the universe it holds.
        fn answering(mut self) -> Self {
            self = self.declaring("shared");
            self.basis = ExclusionBasis::Membership;
            self
        }
    }

    // The trait's methods are `async`; this fixture's body is synchronous.
    #[allow(clippy::unused_async_trait_impl)]
    impl RankedStream for Listed {
        type Item = Term;

        fn ordering_evidence(&self) -> Option<crate::OrderingEvidence> {
            self.ordering.as_ref().map(|catalog| {
                let mut evidence = catalog.evidence();
                if let Some(domain) = &self.domain_override {
                    evidence.domain = domain.clone();
                }
                evidence
            })
        }

        fn unread_key_bound(&self) -> crate::LeadingBound {
            if let Some(bounds) = &self.key_bounds {
                return bounds[self.emitted].clone();
            }
            let Some(catalog) = &self.ordering else {
                return crate::LeadingBound::Unbounded;
            };
            self.items[self.emitted..]
                .iter()
                .fold(crate::LeadingBound::Empty, |bound, item| {
                    bound.union(crate::LeadingBound::Inclusive(
                        catalog.keys(item).expect("fixture key").leading.clone(),
                    ))
                })
        }

        fn candidate_keys(
            &self,
            candidate: &Term,
        ) -> Result<Option<crate::CandidateKeys>, ProtocolError> {
            self.ordering
                .as_ref()
                .map(|catalog| {
                    catalog
                        .keys(candidate)
                        .cloned()
                        .map_err(ProtocolError::Ordering)
                })
                .transpose()
        }

        async fn next(&mut self) -> Result<Option<RankedRow<Self::Item>>, ProtocolError> {
            self.next_attempts += 1;
            if self.native_refusal {
                return Err(ProtocolError::NativeFailure(
                    purrdf_sparql_eval::EvalError::AllocationFailed {
                        construct: "fixture native producer",
                    },
                ));
            }
            let Some(item) = self.items.get(self.emitted).cloned() else {
                return Ok(None);
            };
            self.emitted += 1;
            let rank = u64::try_from(self.emitted).expect("the fixture is small");
            let value = contribution(self.weight, rank, self.k).expect("the contribution fits");
            let drawn_from = self
                .drawn_from
                .clone()
                .map_or(RowBlock::Undeclared, RowBlock::Declared);
            let mut row = RankedRow::new(rank, value, item, drawn_from);
            row.order_keys = self.candidate_keys(&row.item)?;
            Ok(Some(row))
        }

        async fn receipt(&mut self) -> Result<ProducerReceipt, ProtocolError> {
            Ok(ProducerReceipt::Exhausted {
                rows_emitted: u64::try_from(self.emitted).expect("the fixture is small"),
            })
        }

        async fn settle(&mut self) -> Result<crate::ReadSettlement, ProtocolError> {
            if let Some(ordering) = self.ordering_after_settle.take() {
                self.ordering = Some(ordering);
            }
            if let Some(bound) = self.key_bound_after_settle.take() {
                self.key_bounds = Some(vec![bound; self.items.len() + 1]);
            }
            Ok(crate::ReadSettlement {
                attestation: self.attestation(),
                rows_materialised: self.rows_materialised(),
                rows_emitted: None,
            })
        }

        fn contract(&self) -> StreamContract {
            StreamContract::new(
                purrdf_sparql_eval::RankLaw::Ordinal,
                DuplicatePolicy::Unique,
                self.fidelity.clone(),
                self.domains.clone(),
                self.basis,
            )
        }

        async fn exclusion(&mut self, candidate: &Term) -> Result<ExclusionVerdict, ProtocolError> {
            if !self.basis.is_declared() {
                return Err(ProtocolError::ExclusionUnavailable);
            }
            if let Some(ordering) = self.ordering_after_exclusion.take() {
                self.ordering = Some(ordering);
            }
            if let Some(bound) = self.key_bound_after_exclusion.take() {
                self.key_bounds = Some(vec![bound; self.items.len() + 1]);
            }
            Ok(if self.holds.contains(candidate) {
                ExclusionVerdict::Possible
            } else {
                ExclusionVerdict::Excluded
            })
        }
    }

    fn ordering_catalog(
        leading: bool,
        entries: &[(&str, u8, u8)],
    ) -> std::sync::Arc<crate::OrderCatalog> {
        let workspace = purrdf_sparql_eval::WorkspaceCapability::resident();
        let keys = entries
            .iter()
            .map(|(name, lead, tie)| {
                (
                    Term::new(format!("<http://example.org/{name}>")),
                    crate::CandidateKeys::new(
                        if leading {
                            std::slice::from_ref(lead)
                        } else {
                            &[]
                        },
                        std::slice::from_ref(tie),
                        &workspace,
                    )
                    .expect("fixture keys admitted"),
                )
            })
            .collect();
        std::sync::Arc::new(
            crate::OrderCatalog::new(
                crate::OrderingPolicy {
                    semantics: Iri::parse("http://example.org/order").expect("fixture IRI"),
                    leading,
                },
                keys,
            )
            .expect("fixture catalog"),
        )
    }

    fn keyed_stream(
        names: &[&str],
        catalog: std::sync::Arc<crate::OrderCatalog>,
        weight: Score,
    ) -> Listed {
        let mut stream = Listed::new(
            names
                .iter()
                .map(|name| Term::new(format!("<http://example.org/{name}>")))
                .collect(),
            weight,
        );
        stream.ordering = Some(catalog);
        stream
    }

    fn keyed_fusion(streams: Vec<Listed>, weight: Score) -> FusionStream<'static, Listed> {
        let policy = streams[0]
            .ordering
            .as_ref()
            .expect("keyed fixture")
            .policy()
            .clone();
        let profile = FusionProfile::with_decay(
            (0..streams.len())
                .map(|index| (stratum(index), weight))
                .collect(),
            DecayRule::ReciprocalRank { k: K },
            PRECISION_12,
        )
        .expect("fixture profile")
        .with_ordering(policy);
        FusionStream::new(
            streams
                .into_iter()
                .enumerate()
                .map(|(index, stream)| (stratum(index), stream))
                .collect(),
            profile,
        )
        .expect("fixture fusion")
    }

    #[test]
    fn caller_keys_order_indexed_and_pairwise_certification_before_best_rank() {
        for leading in [false, true] {
            let catalog = ordering_catalog(leading, &[("a", 2, 2), ("b", 0, 1), ("c", 1, 0)]);
            let weight = PRECISION_12.score(1); // The declared law quantizes every score to zero.
            let build = || {
                keyed_fusion(
                    vec![keyed_stream(&["a", "b", "c"], catalog.clone(), weight)],
                    weight,
                )
            };
            let mut checked = build();
            let early = poll_once_expect_ready(checked.trailer()).expect("initial evidence");
            let (rows, _) = drain_checked(&mut checked);
            let late = poll_once_expect_ready(checked.trailer()).expect("drained evidence");
            assert_ne!(
                early.ordering.as_ref().unwrap()[&stratum(0)].unread,
                late.ordering.as_ref().unwrap()[&stratum(0)].unread,
                "the remaining source bound changes as rows are read"
            );
            assert_eq!(
                early
                    .evidence_canonical_bytes()
                    .expect("early bytes")
                    .as_slice(),
                late.evidence_canonical_bytes()
                    .expect("late bytes")
                    .as_slice(),
                "immutable evidence bytes do not depend on read depth"
            );
            assert_eq!(early.evidence_id, late.evidence_id);
            assert_eq!(rows, drain(&mut build()));
            let names: Vec<_> = rows.iter().map(|row| row.entity.as_str()).collect();
            assert_eq!(
                names,
                if leading {
                    vec![
                        "<http://example.org/b>",
                        "<http://example.org/c>",
                        "<http://example.org/a>",
                    ]
                } else {
                    vec![
                        "<http://example.org/c>",
                        "<http://example.org/b>",
                        "<http://example.org/a>",
                    ]
                }
            );
        }
    }

    #[test]
    fn a_buffered_better_leading_key_blocks_a_final_higher_score() {
        let catalog = ordering_catalog(true, &[("early", 2, 0), ("best", 0, 0), ("tail", 3, 0)]);
        let weight = PRECISION_12.score(PRECISION_12.scale());
        let mut run = keyed_fusion(
            vec![keyed_stream(&["early", "best", "tail"], catalog, weight)],
            weight,
        );
        let first = poll_once_expect_ready(run.next())
            .expect("certification")
            .expect("best row");
        assert_eq!(first.entity.as_str(), "<http://example.org/best>");
        assert!(first.score < contribution(weight, 1, K).expect("rank-one score"));
        assert_eq!(
            run.rows_pulled[0], 3,
            "the buffered best row was not hidden by its suffix bound"
        );
        assert!(
            !run.exhausted[0],
            "the full-order bound certifies before draining the source"
        );
        let witness = first.order_witness.expect("full-order witness");
        assert!(
            witness
                .unseen
                .is_after(&witness.keys, first.score, &first.entity)
                .expect("same units")
        );
    }

    #[test]
    fn caller_key_conflicts_and_unsound_source_bounds_are_actionable_failures() {
        let weight = PRECISION_12.score(PRECISION_12.scale());
        let first = ordering_catalog(true, &[("same", 1, 0)]);
        let second = ordering_catalog(true, &[("same", 2, 0)]);
        let mut conflict = keyed_fusion(
            vec![
                keyed_stream(&["same"], first.clone(), weight),
                keyed_stream(&["same"], second, weight),
            ],
            weight,
        );
        assert!(matches!(
            poll_once_expect_ready(conflict.next()),
            Err(FusionError::Ordering(
                crate::OrderingError::ConflictingKey { .. }
            ))
        ));
        assert!(matches!(
            poll_once_expect_ready(conflict.trailer()),
            Err(FusionError::Ordering(
                crate::OrderingError::ConflictingKey { .. }
            ))
        ));

        let mut bounded = keyed_stream(&["same"], first.clone(), weight);
        bounded.key_bounds = Some(vec![
            crate::LeadingBound::Inclusive(
                ordering_catalog(true, &[("bound", 2, 0)])
                    .keys(&Term::new("<http://example.org/bound>"))
                    .expect("bound key")
                    .leading
                    .clone(),
            ),
            crate::LeadingBound::Empty,
        ]);
        assert!(matches!(
            poll_once_expect_ready(keyed_fusion(vec![bounded], weight).next()),
            Err(FusionError::Ordering(
                crate::OrderingError::BoundViolated { .. }
            ))
        ));

        let mut widening = keyed_stream(&["same"], first.clone(), weight);
        widening.key_bounds = Some(vec![
            first.evidence().domain,
            crate::LeadingBound::Unbounded,
        ]);
        assert!(matches!(
            poll_once_expect_ready(keyed_fusion(vec![widening], weight).next()),
            Err(FusionError::Ordering(
                crate::OrderingError::BoundLoosened { .. }
            ))
        ));

        let mut missing = keyed_stream(&["same"], first, weight);
        missing.fidelity = RankFidelity {
            completeness: crate::Completeness::Lossy {
                evidence: std::sync::Arc::from("fixture missing candidates"),
            },
            order: crate::OrderFidelity::Faithful,
        };
        missing.domain_override = Some(crate::LeadingBound::Unbounded);
        assert!(matches!(
            poll_once_expect_ready(keyed_fusion(vec![missing], weight).next()),
            Err(FusionError::Ordering(
                crate::OrderingError::Uncertified { .. }
            ))
        ));

        let catalog = ordering_catalog(true, &[("same", 1, 0)]);
        for changed in [
            ordering_catalog(true, &[("same", 1, 1)]),
            ordering_catalog(true, &[("same", 2, 0)]),
        ] {
            let mut stream = keyed_stream(&["same"], catalog.clone(), weight);
            stream.ordering_after_settle = Some(changed);
            let mut run = keyed_fusion(vec![stream], weight);
            assert!(
                poll_once_expect_ready(run.next())
                    .expect("certified row")
                    .is_some()
            );
            for _ in 0..2 {
                assert!(matches!(
                    poll_once_expect_ready(run.trailer()),
                    Err(FusionError::Ordering(
                        crate::OrderingError::EvidenceChanged { .. }
                    ))
                ));
            }
            assert!(matches!(
                poll_once_expect_ready(run.next()),
                Err(FusionError::Ordering(
                    crate::OrderingError::EvidenceChanged { .. }
                ))
            ));
        }

        let catalog = ordering_catalog(true, &[("same", 0, 0), ("other", 1, 0), ("tail", 2, 0)]);
        let first = keyed_stream(&["same", "tail"], catalog.clone(), weight).answering();
        let mut second = keyed_stream(&["other", "tail"], catalog, weight).answering();
        second.ordering_after_exclusion = Some(ordering_catalog(
            true,
            &[("same", 0, 1), ("other", 1, 0), ("tail", 2, 0)],
        ));
        let mut run = keyed_fusion(vec![first, second], weight);
        assert!(matches!(
            poll_once_expect_ready(run.next()),
            Err(FusionError::Ordering(
                crate::OrderingError::EvidenceChanged { .. }
            ))
        ));
        assert!(matches!(
            poll_once_expect_ready(run.trailer()),
            Err(FusionError::Ordering(
                crate::OrderingError::EvidenceChanged { .. }
            ))
        ));

        for settle in [true, false] {
            let mut run = if settle {
                let mut stream =
                    keyed_stream(&["same"], ordering_catalog(true, &[("same", 0, 0)]), weight);
                stream.key_bound_after_settle = Some(crate::LeadingBound::Unbounded);
                keyed_fusion(vec![stream], weight)
            } else {
                let catalog =
                    ordering_catalog(true, &[("same", 0, 0), ("other", 1, 0), ("tail", 2, 0)]);
                let first = keyed_stream(&["same", "tail"], catalog.clone(), weight).answering();
                let mut second = keyed_stream(&["other", "tail"], catalog, weight).answering();
                second.key_bound_after_exclusion = Some(crate::LeadingBound::Unbounded);
                keyed_fusion(vec![first, second], weight)
            };
            let result = if settle {
                poll_once_expect_ready(run.trailer()).map(|_| ())
            } else {
                poll_once_expect_ready(run.next()).map(|_| ())
            };
            for result in [
                result,
                poll_once_expect_ready(run.next()).map(|_| ()),
                poll_once_expect_ready(run.trailer()).map(|_| ()),
            ] {
                assert!(matches!(
                    result,
                    Err(FusionError::Ordering(
                        crate::OrderingError::BoundLoosened { .. }
                    ))
                ));
            }
        }

        for bound in [crate::LeadingBound::Unbounded, crate::LeadingBound::Empty] {
            let tightened = matches!(bound, crate::LeadingBound::Empty);
            let mut stream =
                keyed_stream(&["same"], ordering_catalog(true, &[("same", 0, 0)]), weight);
            stream.key_bounds = Some(vec![crate::LeadingBound::Unbounded; 2]);
            stream.key_bound_after_settle = Some(bound);
            let mut run = keyed_fusion(vec![stream], weight);
            poll_once_expect_ready(run.trailer()).expect("equal or tighter live suffix is valid");
            assert!(!run.exhausted[0], "the callback did not terminate the read");
            if tightened {
                run.streams[0].1.key_bound_after_settle = Some(crate::LeadingBound::Unbounded);
                assert!(matches!(
                    poll_once_expect_ready(run.trailer()),
                    Err(FusionError::Ordering(
                        crate::OrderingError::BoundLoosened { .. }
                    ))
                ));
                assert!(matches!(
                    poll_once_expect_ready(run.next()),
                    Err(FusionError::Ordering(
                        crate::OrderingError::BoundLoosened { .. }
                    ))
                ));
            } else {
                assert_eq!(drain(&mut run).len(), 1);
                assert!(run.exhausted[0]);
                poll_once_expect_ready(run.trailer())
                    .expect("an ended read may retain a conservative getter");
            }
        }

        let catalog = ordering_catalog(true, &[("same", 0, 0), ("other", 1, 0), ("tail", 2, 0)]);
        for bound in [
            crate::LeadingBound::Unbounded,
            crate::LeadingBound::Inclusive(
                catalog
                    .keys(&Term::new("<http://example.org/tail>"))
                    .expect("fixture tail key")
                    .leading
                    .clone(),
            ),
        ] {
            let first = keyed_stream(&["same", "tail"], catalog.clone(), weight).answering();
            let mut second = keyed_stream(&["other", "tail"], catalog.clone(), weight).answering();
            second.key_bounds = Some(vec![crate::LeadingBound::Unbounded; 3]);
            second.key_bound_after_exclusion = Some(bound);
            let mut run = keyed_fusion(vec![first, second], weight);
            assert_eq!(drain(&mut run).len(), 3);
            poll_once_expect_ready(run.trailer()).expect("equal or tighter lookup suffix is valid");
        }
    }

    fn candidate(index: u64) -> Term {
        Term::new(format!("http://example.org/candidate/{index:08}"))
    }

    #[test]
    fn original_native_refusal_stops_repeated_pulls_and_successful_trailers() {
        let mut producer =
            Listed::new(vec![candidate(0)], PRECISION_12.score(PRECISION_12.scale()));
        producer.native_refusal = true;
        let mut run = fusion(
            vec![(stratum(0), producer)],
            PRECISION_12.score(PRECISION_12.scale()),
        );
        let expect_original = |error| {
            assert!(matches!(
                error,
                FusionError::NativeFailure(purrdf_sparql_eval::EvalError::AllocationFailed {
                    construct: "fixture native producer"
                })
            ));
        };
        expect_original(poll_once_expect_ready(run.next()).expect_err("first refusal"));
        expect_original(poll_once_expect_ready(run.next()).expect_err("repeat refusal"));
        expect_original(poll_once_expect_ready(run.trailer()).expect_err("no successful trailer"));
        assert_eq!(
            run.streams[0].1.next_attempts, 1,
            "a failed fusion cannot re-enter its producer"
        );
        assert_eq!(run.streams[0].1.emitted, 0);
    }

    /// Three strata over one universe of `total`, each permuting it within
    /// blocks of four — identity, block reversal, rotation by half a block — so
    /// every candidate is confirmed by every stratum within one block of ranks.
    fn permuted(total: u64, weight: Score) -> FusionStream<'static, Listed> {
        let streams = (0..3)
            .map(|stream| {
                let items = (0..total)
                    .map(|index| {
                        let offset = index % 4;
                        let permuted = match stream {
                            0 => offset,
                            1 => 3 - offset,
                            _ => (offset + 2) % 4,
                        };
                        candidate(index - offset + permuted)
                    })
                    .collect();
                (stratum(stream), Listed::new(items, weight))
            })
            .collect();
        fusion(streams, weight)
    }

    /// Two strata, the second swapping every adjacent pair, so the candidates of
    /// each pair sit at ranks one and two apart in opposite orders and score
    /// exactly alike: the tie-break decides every row.
    fn tied(total: u64, weight: Score) -> FusionStream<'static, Listed> {
        let straight = (0..total).map(candidate).collect();
        let swapped = (0..total).map(|index| candidate(index ^ 1)).collect();
        fusion(
            vec![
                (stratum(0), Listed::new(straight, weight)),
                (stratum(1), Listed::new(swapped, weight)),
            ],
            weight,
        )
    }

    /// Three strata over one declared block whose universes overlap only in
    /// part — everything, the evens reversed, the multiples of three — each
    /// answering lookups, plus an unrestricted stratum that answers none. The
    /// shape where finality is settled by answers, both `Excluded` and
    /// `Possible`, and where a signature moves on an answer rather than a row.
    fn answering(total: u64, weight: Score) -> FusionStream<'static, Listed> {
        let everything: Vec<Term> = (0..total).map(candidate).collect();
        let evens: Vec<Term> = (0..total)
            .rev()
            .filter(|index| index % 2 == 0)
            .map(candidate)
            .collect();
        let thirds: Vec<Term> = (0..total)
            .filter(|index| index % 3 == 0)
            .map(candidate)
            .collect();
        let sparse: Vec<Term> = (0..total)
            .filter(|index| index % 5 == 0)
            .map(candidate)
            .collect();
        fusion(
            vec![
                (stratum(0), Listed::new(everything, weight).answering()),
                (stratum(1), Listed::new(evens, weight).answering()),
                (stratum(2), Listed::new(thirds, weight).answering()),
                (stratum(3), Listed::new(sparse, weight)),
            ],
            weight,
        )
    }

    fn fusion(streams: Vec<(Iri, Listed)>, weight: Score) -> FusionStream<'static, Listed> {
        let weights: BTreeMap<Iri, Score> = streams
            .iter()
            .map(|(iri, _)| (iri.clone(), weight))
            .collect();
        let profile =
            FusionProfile::with_decay(weights, DecayRule::ReciprocalRank { k: K }, PRECISION_12)
                .expect("the fixture profile is valid");
        FusionStream::new(streams, profile).expect("resident fusion setup")
    }

    /// Every frontier candidate is filed exactly once, under the signature and
    /// the key its state has now.
    fn assert_filed(fusion: &FusionStream<'static, Listed>) {
        let filed: usize = fusion
            .selection
            .groups
            .values()
            .map(purrdf_sparql_eval::AdmittedOrderedMap::len)
            .sum();
        assert_eq!(filed, fusion.frontier.len(), "the index holds the frontier");
        for (id, state) in &fusion.frontier {
            let probe = RankProbe {
                keys: state.keys.as_deref(),
                score: state.lower_bound,
                best_rank: state.best_rank(),
                term: id.as_str(),
            };
            let signature = fusion.signature(state).expect("resident signature");
            assert!(
                fusion
                    .selection
                    .groups
                    .get(&signature)
                    .is_some_and(|members| members.contains_key(&probe as &dyn RankOrder)),
                "{} is not filed under its current signature and key",
                id.as_str()
            );
        }
    }

    /// A differential case: its label, how to build it, and whether it must
    /// see a row settled by the tie-break and a lookup answered.
    type Case = (
        &'static str,
        fn() -> FusionStream<'static, Listed>,
        bool,
        bool,
    );

    /// Drain `fusion` one pass of the row loop at a time, holding the indexed
    /// selection to the pairwise one before every step, and count the rows that
    /// won their place on the tie-break.
    fn drain_checked(fusion: &mut FusionStream<'static, Listed>) -> (Vec<FusedRow>, usize) {
        let mut rows = Vec::new();
        let mut tie_wins = 0;
        poll_once_expect_ready(fusion.ensure_initialized())
            .expect("the fixture obeys the protocol");
        loop {
            assert_filed(fusion);
            fusion.threshold = fusion.compute_threshold().expect("the fixture fits");
            poll_once_expect_ready(fusion.observe_exclusions())
                .expect("the fixture answers lookups");
            assert_filed(fusion);
            let mut visits = 0;
            let indexed = fusion
                .select_emittable(&mut visits)
                .expect("the fixture fits");
            let scanned = fusion
                .select_emittable_by_scan(&mut visits)
                .expect("the fixture fits");
            assert_eq!(indexed, scanned, "the index chose a different candidate");
            if indexed.is_some() {
                let row = poll_once_expect_ready(fusion.next())
                    .expect("the fixture obeys the protocol")
                    .expect("a selected candidate is emitted");
                assert_eq!(Some(&row.entity), indexed.as_ref());
                let rival = fusion.frontier.values().any(|rival| {
                    rival.lower_bound.scaled(fusion.profile.precision()) == row.score
                        && fusion.is_final(rival)
                        && rival.keys.as_deref().map(|keys| keys.leading.as_slice())
                            == row
                                .order_witness
                                .as_ref()
                                .map(|witness| witness.keys.leading.as_slice())
                });
                assert_eq!(
                    fusion.last_row_won_a_tie, rival,
                    "the tie flag disagrees with a scan of the rivals"
                );
                tie_wins += usize::from(rival);
                rows.push(row);
                continue;
            }
            match fusion.best_head_index() {
                Some(index) => {
                    poll_once_expect_ready(fusion.pull(index))
                        .expect("the fixture obeys the protocol");
                }
                None => {
                    assert!(
                        poll_once_expect_ready(fusion.next())
                            .expect("the fixture obeys the protocol")
                            .is_none()
                    );
                    return (rows, tie_wins);
                }
            }
        }
    }

    fn drain(fusion: &mut FusionStream<'static, Listed>) -> Vec<FusedRow> {
        let mut rows = Vec::new();
        while let Some(row) =
            poll_once_expect_ready(fusion.next()).expect("the fixture obeys the protocol")
        {
            rows.push(row);
        }
        rows
    }

    /// The indexed selection picks what the pairwise definition picks on every
    /// pass, over plateaus, exact ties and answered lookups — and a fusion
    /// driven through `next` alone emits the same rows as one driven pass by
    /// pass.
    #[test]
    fn the_index_selects_what_the_pairwise_definition_selects() {
        // Each case names what it must exercise, so a fixture that stopped
        // reaching its regime fails here instead of passing vacuously: ties the
        // tie-break had to settle, and lookups answered.
        let cases: [Case; 6] = [
            (
                "collided, past the zero plateau",
                || permuted(1_200, COLLIDING),
                true,
                false,
            ),
            (
                "unit weight",
                || permuted(400, PRECISION_12.score(PRECISION_12.scale())),
                false,
                false,
            ),
            (
                "exact ties, unit weight",
                || tied(300, PRECISION_12.score(PRECISION_12.scale())),
                true,
                false,
            ),
            ("exact ties, collided", || tied(300, COLLIDING), true, false),
            (
                "answered lookups, unit weight",
                || answering(300, PRECISION_12.score(PRECISION_12.scale())),
                false,
                true,
            ),
            (
                "answered lookups, collided",
                || answering(300, COLLIDING),
                true,
                true,
            ),
        ];
        for (label, build, ties, lookups) in cases {
            let mut stepped = build();
            let (checked, tie_wins) = drain_checked(&mut stepped);
            let mut plain = build();
            let drained = drain(&mut plain);
            assert!(!drained.is_empty(), "{label}: the fixture emitted nothing");
            assert_eq!(
                checked, drained,
                "{label}: the two drives emitted different rows"
            );
            assert_eq!(
                stepped.exclusion_lookups, plain.exclusion_lookups,
                "{label}: the two drives paid for different lookups"
            );
            assert!(
                !ties || tie_wins > 0,
                "{label}: no row was settled by the tie-break"
            );
            let asked: u64 = plain.exclusion_lookups.iter().sum();
            assert!(!lookups || asked > 0, "{label}: no lookup was answered");
        }
    }

    /// The selection work a drain of the collided fixture does, and the rows it
    /// emits.
    fn collided_drain_work(total: u64) -> (u64, usize) {
        let mut fusion = permuted(total, COLLIDING);
        let rows = drain(&mut fusion).len();
        (fusion.selection_visits, rows)
    }

    /// **Selection costs a bounded amount per pass, not the frontier's width.**
    ///
    /// Past rank 940 the collided fixture contributes zero everywhere, so no
    /// candidate clears the threshold until every stream is exhausted: the
    /// frontier grows by one candidate per pull, to the length of the streams,
    /// and every row is then emitted from a frontier of that width. A walk of
    /// the frontier on every pass — which is what selection was — reads
    /// `Θ(total²)` states over the drain: 4,819,757 at 2,000 and 150,985,757 at
    /// 8,000, a factor of 31 for a factor of 4.
    ///
    /// Read off the index, the bound is derived rather than fitted. No stream
    /// here declares a basis, so every signature has an empty `pending` and one
    /// of the `2^3` possible `reach` sets: at most eight groups. A pass reads
    /// each group at most twice — once for the best final candidate, once for
    /// the highest unfinished ceiling — and an emission reads each once more
    /// for the tie flag. A drain makes `3 * total` pulls and `total` emissions,
    /// each one pass, plus the pass that finds nothing left:
    /// `16 * (4 * total + 1) + 8 * total = 72 * total + 16`.
    #[test]
    fn selection_work_is_linear_in_a_plateau_as_long_as_the_streams() {
        let (short_work, short_rows) = collided_drain_work(2_000);
        let (long_work, long_rows) = collided_drain_work(8_000);
        assert_eq!(short_rows, 2_000, "the short drain emits every candidate");
        assert_eq!(long_rows, 8_000, "the long drain emits every candidate");
        for (total, work) in [(2_000_u64, short_work), (8_000, long_work)] {
            assert!(
                work <= 72 * total + 16,
                "selection read {work} entries draining {total} candidates, past the \
                 derived bound of {}",
                72 * total + 16
            );
        }
        // And the shape, independently of the constant: four times the input
        // may cost four times the work plus the fixed early plateaus, and a
        // frontier walk's sixteen-fold (or worse) growth is far outside it.
        assert!(
            long_work < 8 * short_work,
            "selection work grew from {short_work} to {long_work} for four times the input"
        );
    }

    /// One stratum at the top of the range, handed to five streams, and read
    /// to the moment three final candidates tie above the threshold while one
    /// unfinished candidate's `U` leaves the fixed-point range and another's
    /// merely reaches the tie. `first` and `second` are the terms of those two,
    /// which decide the order the pairwise walk meets them in.
    fn beyond_the_range(first: &str, second: &str) -> FusionStream<'static, Listed> {
        let huge = Score::from_raw(u128::MAX, PRECISION_12);
        let only = Iri::parse("http://example.org/stratum/only").expect("the fixture IRI is valid");
        let listed = |items: &[&str]| {
            let mut stream = Listed::new(items.iter().map(|item| Term::new(*item)).collect(), huge);
            stream.k = 1;
            stream
        };
        let streams = vec![
            // Names the overflowing candidate and ends, so every stream below
            // may still name it and none of their heads is its own.
            (only.clone(), listed(&[first])),
            // Names the reaching candidate and ends; the stream after it shares
            // the block and stays open, so the candidate is not final.
            (only.clone(), listed(&[second]).declaring("b")),
            (only.clone(), listed(&["e-1", "e-2"]).declaring("b")),
            (only.clone(), listed(&["c-1", "c-2"]).declaring("c")),
            (only.clone(), listed(&["d-1"]).declaring("d")),
        ];
        let profile = FusionProfile::with_decay(
            BTreeMap::from([(only, huge)]),
            DecayRule::ReciprocalRank { k: 1 },
            PRECISION_12,
        )
        .expect("one stratum at the top of the range is a valid profile");
        let mut fusion = FusionStream::new(streams, profile).expect("resident fusion setup");
        poll_once_expect_ready(fusion.ensure_initialized())
            .expect("the fixture obeys the protocol");
        for _ in 0..5 {
            let index = fusion.best_head_index().expect("a stream is still open");
            poll_once_expect_ready(fusion.pull(index)).expect("the fixture obeys the protocol");
        }
        fusion.threshold = fusion.compute_threshold().expect("the threshold fits");
        fusion
    }

    /// **Where an upper bound leaves the range, the walk's answer is the answer.**
    ///
    /// The pairwise walk refuses when it computes an unrepresentable `U` before
    /// it meets a rival that dominates, and answers "nothing yet" when it meets
    /// the dominating rival first — so whether a fusion refuses depends on the
    /// terms' order. Both orders are run: the reaching candidate first, where
    /// the walk answers `None` and a selection that refused on sight would be an
    /// over-refusal; and the overflowing one first, where the walk refuses.
    #[test]
    fn an_upper_bound_beyond_the_range_is_answered_as_the_walk_answers_it() {
        let quiet = beyond_the_range("z-overflows", "a-reaches");
        let mut visits = 0;
        let scanned = quiet.select_emittable_by_scan(&mut visits);
        let indexed = quiet.select_emittable(&mut visits);
        assert!(
            matches!(scanned, Ok(None)),
            "the walk meets the dominating rival first and waits; got {scanned:?}"
        );
        assert!(
            matches!(indexed, Ok(None)),
            "the index must wait exactly as the walk does; got {indexed:?}"
        );

        let loud = beyond_the_range("a-overflows", "z-reaches");
        let scanned = loud.select_emittable_by_scan(&mut visits);
        let indexed = loud.select_emittable(&mut visits);
        assert!(
            matches!(scanned, Err(FusionError::Overflow)),
            "the walk meets the unrepresentable bound first; got {scanned:?}"
        );
        assert!(
            matches!(indexed, Err(FusionError::Overflow)),
            "the index must refuse exactly as the walk does; got {indexed:?}"
        );
    }
}
