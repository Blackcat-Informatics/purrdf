// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! `purrdf-retrieval` — the composition layer over the ranked
//! property-function producers.
//!
//! PurRDF answers ranked retrieval through several relations reached via the
//! evaluator's property-function seam: exact BM25 rows from `purrdf-text`,
//! nearest-neighbour rows from the evaluator's `knn` module, spatial matches
//! from `purrdf-geo`. Each returns its own ranked list under a caller-supplied
//! IRI. What does not exist elsewhere is the layer that turns one request into
//! one answer across all of them: deciding which producers a request reaches,
//! running them, and combining their lists without destroying what each
//! producer knew about its own result.
//!
//! This crate is that layer, composed in four stages:
//!
//! ```text
//! plan(request, registry, statistics) -> Plan
//! compile(Plan, environment)          -> per-stratum SPARQL units
//! execute(units, registry, dataset)   -> per-stratum ranked streams
//! fuse(streams, profile, k)           -> the top k of one ordered answer
//! ```
//!
//! The `k` at the end is the caller's, and it arrives at the **start**: a request
//! states how much of the answer it is for ([`ReadBound`]), because that is what
//! each stratum's depth is derived from. Over strata whose producers declare
//! disjoint candidate blocks the depth is the bound itself, so the compiled unit
//! reads a prefix rather than a corpus — see [`plan`] for the rule and its proof.
//! [`search`] therefore takes no bound of its own, and [`fuse`], which a caller
//! reaches with streams it assembled itself, refuses a bound the streams were not
//! planned for.
//!
//! This build ships all four stages. [`plan`] is the pure planner, with the
//! stage's value ([`Plan`]), the typed request lattice ([`RetrievalRequest`],
//! [`RequestTerm`], [`ReadBound`]), the statistics input planning consults
//! ([`Statistics`]), and the plan's canonical identity ([`PlanId`]). [`compile`] is the semantic
//! admission waist ([`AdmissionEnvironment`], [`AdmissionError`]) that emits the
//! per-stratum SPARQL units a caller can run directly ([`CompiledRetrieval`],
//! [`StratumUnit`]). [`execute`] runs those units independently through
//! `purrdf-sparql-eval` against the caller's own dataset, isolating a stratum's
//! failure in its own
//! [`ProducerStatus`] ([`ExecutionResult`], [`StratumStream`],
//! [`RankedStreamImpl`]). Finally [`fuse`] is the exact fixed-point fusion over
//! the verified ranked-stream protocol ([`RankedStream`], [`FusionStream`],
//! [`FusionProfile`]), bounded by the caller's [`TopK`] because fused
//! enumeration is top-k by construction.
//!
//! [`search`] is those four stages run as one — `fuse ∘ execute ∘ compile ∘
//! plan` — returning a [`SearchResult`] that names both the pinned plan and the
//! fusion profile. It adds no policy of its own: a caller that wants to stop
//! between stages calls the stage functions directly, and [`SearchError`] carries
//! whichever stage refused. A caller that stopped at [`execute`] and later wants
//! to fuse resumes through the same exported bridge `search` itself uses,
//! [`RankedStreamAdapter`], so the two compositions cannot drift.
//!
//! A caller that supplies independent work depths and orders candidates itself
//! takes the unscored branch: plan_candidates, compile_candidates, the same
//! execute or execute_within, then union. CandidateDepths names each selected
//! stratum's own prefix; it consults no fusion k or statistical selectivity.
//! CandidateUnion deduplicates subjects and keeps every producer's original
//! ranks, ending, read cost, fidelity and index evidence. Its canonical subject
//! order encodes a set and adds no relevance order.
//!
//! Every number in the answer those stages assemble is a function of what the
//! producers said about themselves, so what a producer owes this layer is
//! written down in one place: [`producer_contract`]. Sixteen obligations, each
//! with the failure it prevents and with whether this layer *checks* it — a
//! breach is a named refusal — or *believes* it, in which case the entry names
//! the test that proves the shipped producers keep the promise. A host wiring up
//! its own ranked relation reads that before it writes a
//! [`RankedDeclaration`](purrdf_sparql_eval::RankedDeclaration).
//!
//! # Nothing is lost between the stages
//!
//! Each stage knows something the next one structurally cannot, and the answer
//! carries all of it rather than whatever survived to the end. Every applicable
//! producer's own status is in the [`FusionTrailer`] — the strata fusion
//! verified, and the strata that never became a stream because their unit failed
//! or the profile declares no weight for them. Every request term that reached
//! no producer is in [`SearchResult::unserved_terms`] with a typed
//! [`UnservedReason`], because statuses answer per producer and a caller asks
//! per term. Completeness is asserted only by the trailer, which exists only
//! once every stream has reached a terminal status — its own receipt, or the
//! contribution bound the fused top-k stopped reading it at.
//!
//! That includes what each producer declared about its *own* rows. A ranked
//! producer states its duplicate handling, and which blocks of the candidate
//! universe it may name, where it is registered; fusion is the consumer both
//! declarations were written for, so they are carried from the registry to that
//! consumer as a [`StreamContract`] — read at the admission waist into
//! [`StratumUnit`], tagged onto every [`StratumStream`], reported through
//! [`RankedStream::contract`]. A producer that declared
//! [`DuplicatePolicy::Allowed`] is de-duplicated, which is what that policy says
//! its consumer must do; one that declared [`DuplicatePolicy::Unique`] costs no
//! per-stream identity set at all, and is held to its declaration rather than
//! taken on trust — a repeat is refused as
//! [`ProtocolError::DuplicateItem`], naming the entity and the stratum, for
//! however long the fusion runs.
//!
//! What makes a bounded read bounded in *rows pulled* as well as in rows
//! returned is what a producer will say about its own candidates. Told and
//! asked nothing, a candidate cannot certify until every open stream has named
//! it, so strata whose candidates do not overlap are read to their ends however
//! small the caller's top-k. There are two ways out and a producer may offer
//! either:
//!
//! * a [`CandidateDomains`] declaration — a promise about whole blocks, made
//!   once at registration — and fusion skips exactly the streams that provably
//!   cannot name the candidate in hand. It settles finality where the blocks
//!   separate the producers, and not where two producers share a block and
//!   merely happen not to overlap;
//! * an [`ExclusionBasis`], which is permission to *ask*. Fusion puts one
//!   candidate to the stream, once per blocking `(candidate, stream)` pair, and
//!   reads [`ExclusionVerdict::Excluded`] as "this stream will never name it".
//!   That is a measurement against the producer's own index rather than a
//!   promise about rows nobody read, which is why it settles the case the
//!   declaration cannot.
//!
//! The scores do not move under either — what a producer says changes how much
//! is read, never what is returned. A producer that names a candidate its
//! declaration cannot reach is refused as
//! [`ProtocolError::OutsideDeclaredDomain`]; one that excludes a candidate and
//! then names it broke an observation rather than a declaration and is refused
//! as [`ProtocolError::ExclusionContradicted`], so the refusal blames the
//! promise that was actually broken.
//!
//! The domain declaration is read one stage earlier as well, by [`plan`], and
//! there it bounds how much is *materialized* rather than how much of a
//! materialized stream is walked. The reading is **per stratum**: a stratum that
//! declares [`DuplicatePolicy::Unique`] and whose blocks are disjoint from every
//! other surviving stratum's records the request's own bound as its depth, so
//! its emitted `LIMIT` is that bound plus its probe row and its work is flat in
//! the corpus — whatever the strata beside it declared. A stratum that cannot
//! narrow keeps the declared-or-measured bound it always had and takes no
//! neighbour's prefix with it. The two readings answer different questions — how
//! deep the unit reads, and how far the fusion walks what it read — and neither
//! changes an answer.
//!
//! Neither declaration can put the same entity in an answer twice. That is the
//! one property here that is not a producer's to negotiate: a fused answer's
//! entities are pairwise distinct, for every stream set, every policy and every
//! [`TopK`]. What the declaration chooses is only how a repeat is dealt with —
//! silently removed under `Allowed`, refused under `Unique`, because a producer
//! that broke a promise about its index has a stream whose ranks a consumer
//! needs to be told about rather than quietly served from.
//!
//! The same route carries what the *index* behind those rows attested. A
//! relation's cursor is the only party that knows which generation of its index
//! answered and whether that generation was whole, and neither fact is visible
//! in the dataset snapshot, the query text or the registry fingerprint — an
//! index can rebuild with every one of those unchanged. So [`execute`] reads it
//! off the governed receipt of the run that produced the rows, tags every
//! [`StratumStream`] with it, and [`FusionStream`] reads it through
//! [`RankedStream::attestation`] *before* pulling a row. It reaches the answer
//! three ways: verbatim in [`FusionTrailer::attestations`], as
//! [`FusionTrailer::exactness`] — which says whether a fused score may be read
//! as a number or only as an estimate — and digested into
//! [`SearchResult::evidence_id`], so two answers assembled from differently-aged
//! indexes are distinguishable even when every other identity matches.
//!
//! Neither is the depth a read was cut at. A unit is emitted one row deeper than
//! its stratum reads, and that probe row is what separates
//! [`ProducerStatus::DepthReached`] from [`ProducerStatus::Exhausted`] — the
//! difference between "the plan stopped me" and "this is all there is". The
//! probe is a read and never a value: it is never emitted onto the stream,
//! never ranked, and no plan field, identity or *arithmetic* of the answer
//! moves by one because of it. It is counted in exactly one number, and that
//! number is the one that asks what the read cost rather than what the answer
//! is made of — [`StratumResolution::rows_materialised`], where excluding it
//! would report a read as cheaper than it was by exactly the row that makes its
//! ending observable. Where the row is past the registry's
//! declared bound rather than merely past the depth, the producer contradicted
//! its own declaration and the run is refused
//! ([`ExecutionError::RowBoundBreached`]) rather than reported as either
//! ending.
//!
//! One producer shape cannot be asked for that row at all — one that takes its
//! depth as an argument and was planned at a depth already on its declared row
//! bound, because raising the argument past the declaration would ask the producer
//! to breach its own registration. Such a read has an ending nobody can observe, so
//! it reports neither of the two above: [`ProducerStatus::RowBoundReached`] names
//! the producer's declared bound as the stopper and claims nothing about what lies
//! below it.
//!
//! A unit running a query text a *caller* supplied rather than one [`compile`]
//! rendered is the other read this layer will not certify. It bounds only the outside
//! of such a text, and a bound inside it — a `LIMIT` on a sub-`SELECT`, a pattern
//! matching less than the producer holds — decides the read where this layer cannot
//! see it. So that read ends [`ProducerStatus::SuppliedQueryEnded`], which names the
//! caller's own text as the stopper. It still runs, still ranks, still reports
//! `DepthReached` when a row past the depth really did arrive, and still refuses a
//! producer that beat its own declaration; what it cannot carry is the completeness
//! claim.
//!
//! Rank order is not carried there, because it is not a per-producer variable.
//! Every ranked stream owes its consumer the same law — 1-based, contiguous,
//! ascending ranks — and [`FusionStream`] enforces it row by row against the
//! next rank it expects from that stream, refusing a lower rank as
//! [`ProtocolError::OutOfOrderRanks`] and a higher one as
//! [`ProtocolError::NonContiguousRanks`]. The only other quantity fusion can
//! observe is the contribution, which it computes itself and refuses on
//! mismatch, so the producer supplies no term of it; a rank claim read in
//! contribution space would instead refuse conforming streams for the
//! consumer's own quantization.
//!
//! # Fusion is a law, not a knob
//!
//! A [`FusionProfile`] fixes the decay rule and its smoothing constant, every
//! stratum's weight and the total tie-break; the admitted contribution count
//! and the score ceiling follow from the weights, because a candidate may
//! surface at most once per stratum. Weights are read as ratios and never as
//! absolute quantities. Each value carries its explicitly selected [`Precision`];
//! combining different units is refused. The law is content-addressed, so an
//! answer names exactly which precision and decay produced it. Contributions
//! are exact unsigned [`Score`] values computed with checked arithmetic;
//! an unrepresentable result is a loud [`FusionError::Overflow`]. Wide
//! intermediates are computed through the shared exact arithmetic home.
//!
//! The law's decay rule, its weights, the fixed-point scale and a stratum's
//! depth are one coupled quantity: past a depth those first three decide,
//! adjacent ranks stop producing distinct contributions and the fused score
//! stops separating them. Nothing errors there and nothing becomes
//! nondeterministic — the declared tie-break is total, so the order simply falls
//! through to its later keys — which is exactly the kind of quiet degradation
//! this crate refuses to leave unsaid. It is said rather than refused:
//! [`FusionProfile::monotone_depth`] reports the exact bound before a plan runs,
//! and the fused trailer reports, per stratum, how deep the answer in hand was
//! actually read against it.
//!
//! Which rule a profile names decides how much depth a weight can buy.
//! [`DecayRule::ReciprocalRank`] truncates the reciprocal before applying the
//! weight, so every weight at or above one shares a bound near `sqrt(scale)` ranks.
//! [`DecayRule::WeightedReciprocalRank`] folds the weight into the numerator —
//! the same quantity, one exactly-rounded division instead of two truncations —
//! and its bound runs to roughly `sqrt(scale · w)`. At scale twelve, a stratum
//! read fourteen million ranks deep is admissible at a weight of two hundred.
//! Read in reverse, that relation is a design calculus: under the weighted rule
//! a deep stratum *needs* a heavy enough weight, and a profile that underweights
//! one answers at a coarser rank resolution, which it reports. See
//! [`FusionProfile`] for the derivation in both directions.
//!
//! # A composition outside the kernel
//!
//! Nothing in `purrdf-core` or the property-function seam changes to admit this
//! layer, and no relation implements anything extra to participate. The
//! declaration lives beside the registry, supplied where a producer is wired up
//! (`purrdf_sparql_eval::PropertyFunctionRegistry::register_ranked`) and read
//! back by IRI, so a producer states which request terms it accepts and how its
//! rows rank — declarative data, never a function pointer — while every relation
//! that has nothing to do with ranked retrieval says nothing at all.
//!
//! # One stratum, one producer
//!
//! A stratum is served by exactly one producer, refused at the point the
//! configuration is committed
//! (`purrdf_sparql_eval::PropertyFunctionRegistry::register_ranked`) and again at
//! the admission waist for an edited plan.
//!
//! A rank is meaningful only inside the list that assigned it, so merging two
//! ranked lists needs either a comparable score — which a rank is not — or a
//! fusion rule, and this crate **is** the fusion rule. Two producers under one
//! stratum have neither, so their rows could only be concatenated: the second
//! producer's best row would surface below the whole of the first's output and
//! decay as though it had lost to rows it never competed with, a candidate both
//! produced would appear twice in one stratum's stream, and a first producer that
//! filled the depth would leave the second contributing nothing.
//!
//! The rule costs no configuration, because every configuration splits cleanly.
//! Co-stratum ranks are well defined iff the producers' ranks are comparable;
//! ranks are comparable iff the producers share a scoring law; and producers
//! sharing a scoring law can merge internally, by their own scores, below the
//! seam. So there are exactly two ways to express what a shared stratum was
//! reaching for, and the refusal names both:
//!
//! * **shards, per-language segments, a partitioned index** — anything whose
//!   scores are already comparable, with no weight meant to stand between them —
//!   merge inside ONE producer, which owns that comparability;
//! * **different scoring laws** — one stratum each, where the weighted sum across
//!   strata is the design rather than an accident. Taking this exit for shards
//!   would distort the score rather than merge it, because each stratum is a
//!   summand: a candidate held by two shards-as-strata would collect two
//!   contributions where the host meant one family's worth.
//!
//! The first exit takes **two** things, not one: comparable scores, *and* a
//! weighting that can ride inside the score. Sharing a law buys only the first,
//! and this is the case the rule is most often read past. Two classes over one
//! embedding space — a heading class and a body class — share a law in every
//! sense, but if the host means one to **outweigh** the other and the shared
//! score is a *bounded* metric (a cosine distance in `[0, 2]`, lower-better), the
//! merge cannot carry the weight. Sorting merged by `d / w`, a heading beats a
//! body hit only past a similarity edge of `(1 - s_c)(1 - w_h / w_c)`: at a
//! weight ratio of one half that is `0.45` against a body similarity of `0.1` but
//! `0.0005` against `0.999` and exactly zero against a perfect match. The edge
//! vanishes precisely where the top-k contest is decided and is largest for the
//! worst matches, so the weighting is both backwards and silently lost — an
//! unweighted merge still returns a plausible ranking. Such a pair takes the
//! **second** exit despite the shared law, because a [`FusionProfile`] weight
//! acts in rank space — and rank space is what a stratum is. An unbounded score
//! needs none of this: BM25F's field weights are natively a multiplicative weight
//! the score carries at every magnitude, so that case merges inside one producer
//! as the first exit says. The question to ask over a shared law is therefore:
//! *do you want these two weighted differently, and is the score bounded?*
//!
//! # It mints no vocabulary
//!
//! Producers, strata and weights are **caller-supplied configuration**. There is
//! no default registry, no built-in producer, and no fabricated namespace.
//! Fixtures use `example.org`. A configuration that names nothing is refused;
//! it is never guessed.
//!
//! # Exact where identity is concerned
//!
//! A plan's identity is a domain-separated BLAKE3 digest over a versioned,
//! canonical, length-framed encoding ([`Plan::canonical_bytes`]) — never over a
//! JSON document or a `Hash`. The encoding sorts map entries, so it is a pure
//! function of the plan's fields and is byte-identical on every target.
//!
//! A fused answer carries **three** such identities, and they answer three
//! different questions about it. [`PlanId`] names the question that was asked;
//! [`FusionProfileId`] names the law the rows were fused under; and
//! [`EvidenceId`] names the index generations that answered, digested over the
//! per-stratum attestation map in [`FusionTrailer::attestations`] and over which
//! strata answered the exclusion lookups the rows were certified on. The third
//! exists because the first two are derived from configuration, and
//! configuration is exactly what does not change when an index is rebuilt
//! underneath a running system: the same plan under the same law over a rebuilt
//! index returns different rows while both other identities stay byte-identical.
//! Two answers are comparable iff all three agree — one equality comparison over
//! a triple, rather than a map diff each caller would write differently.
//!
//! The third moves for a reason a producer has to supply, so it is the one
//! identity a misconfigured registry can silently flatten: an index that attests
//! nothing makes every answer over every generation of it carry one
//! [`EvidenceId`]. What a generation owes — that it move exactly when the rows
//! that can be returned move, and that the producer say whether it is a
//! content-derived digest or a host-scoped label — is A13 of
//! [`producer_contract`].
//!
//! What an index attested is a different kind of fact from how a read ended, and
//! it is kept apart from one deliberately. A producer's terminal
//! [`ProducerStatus`] says who stopped the read — the planned depth, the producer's
//! own declared row bound, a caller's own query text, fusion's contribution bound, the
//! producer's refusal of the terms, or a failed run —
//! and only [`ProducerStatus::Exhausted`] claims a stratum's rows ran out. An
//! incomplete *index* is none of those: it is true from the instant the stream
//! opened and stays true however the read ends, so it is read from
//! [`RankedStream::attestation`] before the first row is pulled. Held as a
//! terminal status it would be overwritten by a bounded stop — a stream a top-k
//! stopped never returns a receipt — and would vanish exactly in the runs where
//! the bound mattered. Held as an attestation, a stratum that was both stopped
//! and short reports both facts.
//!
//! That is also what keeps a fused score honest. A stratum serving from a short
//! index omits whatever its missing shard held, so a candidate that shard would
//! have named is summed one contribution light. Labelling that "exact" would be
//! a bound on the read becoming a value, and labelling it a *lower bound* would
//! be worse: this layer scores by rank, so the omission also promotes every row
//! behind the missing one into a rank it did not earn, and a one-sided name is
//! right about the first direction and wrong about the second.
//! [`FusionTrailer::exactness`] says which reading applies —
//! [`ScoreExactness::Exact`], or [`ScoreExactness::Estimated`] naming the
//! responsible strata on each side — [`FusedRow::interval`] carries the size of
//! each for one row, and the rows are returned either way, because a degraded
//! stratum still produced real rows in a real order.
//!
//! The same applies, for the same reason, to a producer whose *search* is
//! approximate rather than whose index was short: rows that were due did not
//! arrive. What that producer declared about itself is carried to the answer
//! beside the attestation, in [`FusionTrailer::fidelities`].
//!
//! # No float is ever computed with
//!
//! Every number this layer derives — a stratum weight, a reciprocal-rank
//! contribution, a fused score, a per-stratum depth and the selectivity that
//! bounds it — is exact integer or base-10 fixed-point arithmetic, and the
//! crate root carries `#![deny(clippy::float_arithmetic)]` so no second path
//! can be reintroduced. This is the same denial `purrdf-text` and `purrdf-geo`
//! carry, for the same reason: an order computed in binary floating point is
//! not reproducible across targets, and it cannot be an identity — `0.0` and
//! `-0.0` are two spellings of one value and `NaN` is not equal to itself.
//!
//! The denial has **no exception**, not even a narrow one. A caller-supplied
//! embedding is the only float in the crate ([`RequestTerm::Vector`]), and it
//! is carried, never computed with: it is compared by
//! [`f32::to_bits`](f32::to_bits) — a total, reflexive function, which is what
//! makes `RequestTerm`'s `Eq` genuine — encoded into a plan's canonical bytes by
//! the same bit pattern, and written into the emitted query as that bit pattern
//! in hex ([`encode_embedding`]). All three readings are the one identity, which
//! is why two plans that are equal compile to one query and two that are not
//! never do. Storing a float and doing arithmetic on one are different acts, and
//! only the second is refused.
//!
//! Optimization guide: <https://blackcat-informatics.github.io/purrdf/guides/crates/retrieval.html>
#![doc(
    html_logo_url = "https://raw.githubusercontent.com/Blackcat-Informatics/purrdf/main/docs/purrdf-logo.svg"
)]
#![doc(
    html_favicon_url = "https://raw.githubusercontent.com/Blackcat-Informatics/purrdf/main/docs/purrdf-logo.svg"
)]
#![forbid(unsafe_code)]
#![deny(clippy::float_arithmetic)]

mod admission;
mod candidate;
mod canonical;
mod compile;
mod document;
mod embedding;
mod error;
mod execute;
mod executor;
mod fixed;
mod fuse;
mod fusion_profile;
mod fusion_stream;
mod id;
mod iri;
mod matching;
mod ordering;
mod plan;
mod planner;
mod ranked_stream;
mod reciprocal_rank;
mod render;
mod request;
mod scope;
mod score;
mod search;

pub use ordering::{
    CandidateKeys, LeadingBound, ORDER_CATALOG_DOMAIN, OrderBound, OrderBytes, OrderCatalog,
    OrderWitness, OrderingError, OrderingEvidence, OrderingPolicy, OrderingStatus,
};

pub use purrdf_core::query_scope::{
    ConstraintCounts, ConstraintDecision, ScopeCounters, ScopeError,
};
pub use scope::{
    ConstraintBinding, ConstraintBindings, ScopedExecution, ScopedFusedAnswer, ScopedFusedRow,
    ScopedRow, ScopedRows, ScopedSearch, ScopedStratum,
};
mod statistics;
mod union;

/// The sixteen obligations a ranked producer owes this layer, and who holds it
/// to each one.
///
/// Documentation only — this module declares no item. It is the crate's
/// `PRODUCER-CONTRACT.md` rendered here so that a host writing a
/// [`purrdf_sparql_eval::PropertyFunction`] reads the contract beside the types
/// that enforce it, rather than in a file it has to go and find.
///
/// Every entry states the obligation, the failure it prevents, and whether the
/// layer *checks* it — a breach is a named refusal — or *believes* it, in which
/// case a breach is a wrong answer and the entry names the test that proves the
/// shipped producers keep the promise.
#[doc = include_str!("../PRODUCER-CONTRACT.md")]
pub mod producer_contract {}

#[doc(hidden)]
pub mod fixture;

pub use admission::{AdmissionEnvironment, AdmissionError, BoundMode, PlanDefect};
pub use candidate::{
    CandidateDepths, CandidateEncodingError, CandidatePlan, CandidatePlanError, CompiledCandidates,
    compile_candidates, plan_candidates,
};
pub use compile::{
    CompiledRead, CompiledRetrieval, PlannedResolution, ReadSchedule, StratumUnit, UnitError,
    UnitExclusionError, compile,
};
pub use embedding::{EmbeddingError, decode_embedding, encode_embedding};
pub use error::{CanonicalSection, FusionError, PlanError, ProfileRefusal, StatisticsDimension};
pub use execute::{
    CandidateExecutionResult, ExecutionError, ExecutionResult, RankedStreamImpl, ReadStratum,
    StratumStream, StreamEnding, WitnessError, execute, execute_scoped_in_read,
    execute_scoped_within, execute_within,
};
pub use executor::block_on;
pub use fuse::{FusionResult, TopK, fuse};
pub use fusion_profile::{DecayRule, FusionProfile, TieBreak};
pub use fusion_stream::{
    CandidateId, CounterReading, FusedRow, FusionStream, FusionTrailer, OBSERVED_COUNTER_COUNT,
    ObservedCounter, ProducerStatus, ScoreExactness, ScoreInterval, StratumResolution,
};
pub use id::{
    EVIDENCE_ID_BYTES, EVIDENCE_ID_DOMAIN, EVIDENCE_VERSION, EvidenceId, FUSION_PROFILE_ID_BYTES,
    FUSION_PROFILE_ID_DOMAIN, FUSION_PROFILE_VERSION, FusionProfileId, PLAN_ID_BYTES,
    PLAN_ID_DOMAIN, PLAN_VERSION, PlanId,
};
pub use iri::{Iri, Term};
pub use matching::{PlacementError, PlacementReason};
pub use plan::{
    DepthCause, DepthInputs, Plan, PlanOrigin, ProducerBinding, ProducerDecision, RejectionReason,
    StatisticsEntries, StatisticsEntry, StatisticsSnapshot, UnservedReason, UnservedTerm,
};
pub use planner::{depth_cause, depth_from, plan};
pub use ranked_stream::{
    ExclusionVerdict, ProducerReason, ProducerReceipt, ProtocolError, RankedRow, RankedStream,
    ReadSettlement, RowBlock, StreamContract, StreamFailure,
};
pub use reciprocal_rank::{ClassWidth, CrossingRank, MonotoneDepth, ToleratedDepth};
pub use reciprocal_rank::{
    contribution, contribution_under, crossing_rank_at, threshold_at, weighted_contribution,
};
pub use render::{RenderError, observed_resolution};
pub use request::{Metric, ReadBound, RequestTerm, RetrievalRequest};
pub use search::{
    FallibleSearchError, RankedStreamAdapter, SearchError, SearchResult, search, search_ordered,
    search_scoped, search_scoped_fallible, search_scoped_fallible_ordered, search_scoped_ordered,
};
pub use statistics::Statistics;
pub use union::{CandidateUnion, UnionCandidate, UnionError, UnionFailure, UnionProducer, union};

// Signed lexical request endpoints remain independent of unsigned fusion units.
pub use fixed::{Fixed, RECIP_K};
pub use score::{Precision, Score};
// The registry instance identity a plan records. Re-exported for the same
// reason: `Plan::registry_instance_id` is a value a caller compares against a
// live Registry.
pub use purrdf_sparql_eval::RegistryId;
// The producer's declared stream contract. Re-exported because `StreamContract`
// is built from it and a caller assembling a stream of its own must be able to
// name it without depending on the evaluator crate.
pub use purrdf_sparql_eval::DuplicatePolicy;
// Which blocks of the candidate universe a ranked producer may name, and the
// caller-named tag one block is identified by. Re-exported for the same reason
// `DuplicatePolicy` is: `StreamContract` carries one, `FusionTrailer` reports a
// map of them, and a caller assembling a stream of its own — or auditing an
// answer — must be able to name the type without depending on the evaluator
// crate.
pub use purrdf_sparql_eval::{CandidateDomains, DomainTag};
// What a producer attests about the index behind its rows. Re-exported for the
// same reason: `RankedStream::attestation` returns one and `FusionTrailer`
// reports a map of them, so a caller implementing a stream or reading a trailer
// must be able to name these types — and match on `ServiceLevel::Incomplete` —
// without taking a dependency on the evaluator crate itself.
pub use purrdf_sparql_eval::{IndexGeneration, PfAttestation, ServiceLevel};
// What a producer promises about the rows it can name. Re-exported for the same
// reason again, and with one of its own: a caller reading an answer has to be
// able to `match` on `Completeness::Lossy` and `OrderFidelity::Perturbed` to get
// at the producer's verbatim evidence, and the second of those is the only way
// to learn that a score carries no finite bound at all. A consumer that can read
// the verdict but cannot name the types in it has been handed half a seam.
pub use purrdf_sparql_eval::{Completeness, OrderFidelity, RankFidelity, RankLaw, RankSource};
// What a producer's exclusion answer is a fact about. Re-exported for the same
// reason the three above are: `StreamContract` carries one, a caller assembling
// a stream of its own states it positionally, and a caller reading a producer's
// declaration back off a registry must be able to name the type without
// depending on the evaluator crate.
pub use purrdf_sparql_eval::ExclusionBasis;
