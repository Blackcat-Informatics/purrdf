// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Exact-occurrence substring selection following a completed GTS read.

use core::convert::Infallible;
use core::ops::ControlFlow;
use std::borrow::Cow;

use std::collections::TryReserveError;

use purrdf_lex::cbor::head::head_len;

use super::{
    GraphReader, InitialReadEvidence, Segment, SelectionCapture, Unit, VerifiedBlob,
    read_with_observations,
};
use crate::v2::fields::{Fields, push};
use crate::v2::summary::{
    authorize_prefixes, compare_string_index_frame, literal_probe_work, payload_holds_unit,
};
use crate::v2::{
    DIGEST_LENGTH, FrameRecordFinding, FrameSignatures, ReadError, ReadFailure, ReadGraph,
    ReadLimits, SignatureInputs, SummaryClaim, ValueName,
};

type Digest = [u8; DIGEST_LENGTH];

mod attachments;
pub use attachments::{AttachmentRead, AttachmentStatus};

#[cfg(test)]
mod tests;

/// Exact location and name of one substring-search occurrence (P7 §3.9b).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SubstringTarget {
    /// File-relative segment ordinal.
    pub segment: u64,
    /// Ordinary frame position within the segment.
    pub position: u64,
    /// Member position, absent for a standalone blob or chunk frame.
    pub member: Option<u64>,
    /// The unit-domain digest and exact decoded length, both checked on a request.
    pub name: ValueName,
}

/// The result of probing a string index before an exact search.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubstringDecision {
    /// The probe establishes neither a possible match nor an authorized exclusion.
    Unknown,
    /// Every filter test was positive and requires exact confirmation.
    Possible,
    /// Verified and authenticated evidence excludes the literal in this occurrence.
    Exclude,
}

impl SubstringDecision {
    /// The registry's ASCII text for this decision.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Possible => "possible",
            Self::Exclude => "exclude",
        }
    }
}

/// A substring probe result for the exact requested occurrence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SubstringPlan {
    /// Result of selection.
    pub decision: SubstringDecision,
    /// Requested occurrence, including for an unknown decision.
    pub target: SubstringTarget,
    /// Effective identifier when applicable verified evidence was probed.
    pub index_id: Option<Digest>,
    /// First qualifying signer when the probe authorizes exclusion.
    pub signer: Option<Digest>,
}

impl SubstringPlan {
    fn encoded_response_bytes(&self) -> usize {
        const OPTION_PREFIX_BYTES: usize = 2;
        let digest = head_len(DIGEST_LENGTH as u64) + DIGEST_LENGTH;
        let optional_digest = |present| OPTION_PREFIX_BYTES + usize::from(present) * digest;
        // The unit name is [1, digest]. Segment is a host coordinate.
        let unit_name = head_len(2) + head_len(1) + digest;
        let target = head_len(4)
            + head_len(self.target.position)
            + OPTION_PREFIX_BYTES
            + self.target.member.map_or(0, head_len)
            + unit_name
            + head_len(self.target.name.length);
        let decision = self.decision.as_str().len();
        head_len(4)
            + head_len(decision as u64)
            + decision
            + target
            + optional_digest(self.index_id.is_some())
            + optional_digest(self.signer.is_some())
    }
}

/// An occurrence and its work grant in an ordered, single-literal probe batch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SubstringProbe {
    /// The requested occurrence, identified by its exact coordinate and name.
    pub target: SubstringTarget,
    /// Maximum number of potential filter tests for this occurrence.
    pub probe_limit: u64,
}

/// Refusal to produce the complete ordered list of substring decisions.
#[derive(Debug)]
#[non_exhaustive]
pub enum SubstringPlanBatchError {
    /// The number of requested occurrences exceeds the read's item grant.
    ItemLimit {
        /// Number of requested occurrences, counting repeats.
        attempted: u64,
        /// Inclusive occurrence ceiling.
        limit: u64,
    },
    /// The encoded decisions exceed the caller's output grant.
    OutputLimit {
        /// Encoded bytes through the first decision beyond the ceiling.
        attempted: u128,
        /// Inclusive encoded byte ceiling.
        limit: u64,
    },
    /// The result list could not acquire storage.
    Allocation(TryReserveError),
}

impl core::fmt::Display for SubstringPlanBatchError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::ItemLimit { attempted, limit } => {
                write!(
                    f,
                    "{attempted} substring probes exceed the item ceiling of {limit}"
                )
            }
            Self::OutputLimit { attempted, limit } => {
                write!(
                    f,
                    "{attempted} substring decision bytes exceed the output ceiling of {limit}"
                )
            }
            Self::Allocation(error) => error.fmt(f),
        }
    }
}

purrdf_lex::error_source!(SubstringPlanBatchError { Allocation });
thin_rust_error::variant_from!(SubstringPlanBatchError { Allocation(TryReserveError) });

impl thin_rust_error::StructuredError for SubstringPlanBatchError {
    thin_rust_error::error_visit! {
        ItemLimit { attempted, limit } => "gts-substring-plan-item-limit" {
            "attempted" => Unsigned(u128::from(*attempted)),
            "limit" => Unsigned(u128::from(*limit)),
        },
        OutputLimit { attempted, limit } => "gts-substring-plan-output-limit" {
            "attempted" => ByteCount(*attempted),
            "limit" => ByteCount(u128::from(*limit)),
        },
        Allocation(cause) => "gts-substring-plan-allocation" { "cause" => Cause(cause) },
    }
}

/// Coverage of the exact match result for one occurrence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubstringCoverage {
    /// Attested exclusion skips all access to the retained occurrence body.
    Excluded,
    /// The verified decoded occurrence was supplied to the exact matcher.
    Scanned {
        /// Decoded body bytes supplied at query time.
        body_bytes: u64,
    },
    /// This read cannot supply the exact occurrence under the requested audience.
    Incomplete,
}

/// Result of selecting and, where needed, scanning one occurrence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SubstringSearch {
    /// Decision and provenance of the filter probe.
    pub plan: SubstringPlan,
    /// Coverage of the exact match result.
    pub coverage: SubstringCoverage,
}

/// An exact matcher's request to inspect bytes or deliver a match.
/// Joined searches use wide logical positions and byte counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubstringVisit<N = u64> {
    /// Total decoded byte count to inspect, delivered before matching starts.
    Body(N),
    /// Exact decoded byte offset of a match.
    Match(N),
}

/// Substring evidence owned by a completed read of an immutable input.
///
/// Verified clear blob and chunk occurrences expose their exact decoded bodies.
/// A noncurrent opener withholds all filters. Exact scans remain available
/// for verified clear units in readable registry 3 segments after final framing.
/// The reader retains their decoded bytes once during the whole read.
/// Selection cannot switch to another input or accept a replacement body.
/// The caller authenticates the audience whose opaque label it supplies.
pub struct WholeSubstringRead<'a> {
    audience: &'a [u8],
    item_limit: u64,
    literal_limit: u64,
    occurrences: Vec<UnitOccurrence<'a>>,
    blobs: Vec<VerifiedBlob<'a>>,
    retained_units: Vec<Cow<'a, [u8]>>,
}

purrdf_hash::debug_non_exhaustive!(['a] WholeSubstringRead<'a> {});

impl<'a> WholeSubstringRead<'a> {
    pub(in crate::v2) fn from_forward(
        audience: &'a [u8],
        limits: ReadLimits,
        mut evidence: Substrings<'a>,
        signatures: &[FrameSignatures],
    ) -> Self {
        evidence.authorize(signatures);
        Self {
            audience,
            item_limit: limits.second_generation.items,
            literal_limit: limits.second_generation.payload.decoded_bytes_per_frame,
            occurrences: evidence.occurrences,
            blobs: Vec::new(),
            retained_units: evidence.retained_units,
        }
    }

    /// Read the supplied image under the given bounds, trust and audience.
    ///
    /// The original read checks the actual frame boundaries, filters and
    /// signatures and pays the corresponding read charges. A read that
    /// cannot complete final framing yields no usable occurrences.
    ///
    /// # Errors
    /// Returns whole-read and evidence allocation failures.
    #[expect(
        clippy::result_large_err,
        reason = "preserve the whole reader's typed failure without allocating an error"
    )]
    pub fn read(
        bytes: &'a [u8],
        limits: ReadLimits,
        signatures: &SignatureInputs<'_>,
        audience: &'a [u8],
    ) -> Result<Self, ReadError> {
        let mut checked = Self {
            audience,
            item_limit: limits.second_generation.items,
            literal_limit: limits.second_generation.payload.decoded_bytes_per_frame,
            occurrences: Vec::new(),
            blobs: Vec::new(),
            retained_units: Vec::new(),
        };
        let observations = InitialReadEvidence {
            selection: SelectionCapture::Substrings,
            ..InitialReadEvidence::default()
        };
        if let ReadGraph::Second(mut graph) =
            read_with_observations(bytes, limits, signatures, None, observations)?
            && let Some(substrings) = graph.substrings
        {
            checked.occurrences = substrings.occurrences;
            checked.retained_units = substrings.retained_units;
            let mut blobs = checked
                .occurrences
                .iter_mut()
                .filter_map(|record| match &mut record.body {
                    BodyLocation::Blob(index) => Some(index),
                    BodyLocation::Retained(_) => None,
                })
                .peekable();
            let mut original = 0;
            let mut retained = 0;
            graph.blobs.retain(|_| {
                let selected = blobs.next_if(|index| **index == original);
                original += 1;
                if let Some(record) = selected {
                    *record = retained;
                    retained += 1;
                    true
                } else {
                    false
                }
            });
            checked.blobs = graph.blobs;
        }
        Ok(checked)
    }

    #[cfg(test)]
    pub(in crate::v2) fn verified_index_items(&self) -> Vec<u64> {
        self.occurrences
            .iter()
            .filter_map(|unit| unit.index.as_ref().map(|index| index.position + 1))
            .collect()
    }

    /// List the verified clear unit occurrences for the authorized audience.
    pub fn occurrences(&self, audience: &[u8]) -> impl Iterator<Item = SubstringTarget> + '_ {
        let allowed = audience == self.audience;
        self.occurrences
            .iter()
            .take(if allowed { self.occurrences.len() } else { 0 })
            .map(|occurrence| occurrence.target)
    }

    /// Select one occurrence without accessing its decoded body or verifying
    /// a signature again. The work limit counts all potential filter tests.
    #[must_use]
    pub fn probe(
        &self,
        target: SubstringTarget,
        audience: &[u8],
        literal: &[u8],
        probe_limit: u64,
    ) -> SubstringPlan {
        self.select(target, audience, literal, probe_limit).0
    }

    /// Admit the occurrence count before transferring or reading a probe batch.
    ///
    /// # Errors
    /// Returns the item limit refusal when the count exceeds the inclusive ceiling.
    pub const fn admit_probe_count(
        count: usize,
        item_limit: u64,
    ) -> Result<(), SubstringPlanBatchError> {
        if count as u64 > item_limit {
            return Err(SubstringPlanBatchError::ItemLimit {
                attempted: count as u64,
                limit: item_limit,
            });
        }
        Ok(())
    }

    /// Return decisions for one literal in the supplied occurrence order.
    ///
    /// The read's item ceiling counts all requested entries, including repeats.
    /// The output ceiling counts the sum of the P1 encoded decision records
    /// under P7 §3.9d. Exact fit succeeds. Each decision uses its own probe
    /// limit and only the evidence of this read and the supplied audience.
    ///
    /// # Errors
    /// Returns an item, encoded output, or allocation refusal without any
    /// partial list.
    pub fn probe_plans(
        &self,
        probes: &[SubstringProbe],
        audience: &[u8],
        literal: &[u8],
        output_limit: u64,
    ) -> Result<Vec<SubstringPlan>, SubstringPlanBatchError> {
        Self::admit_probe_count(probes.len(), self.item_limit)?;
        let mut plans = Vec::new();
        let mut encoded = 0;
        for probe in probes {
            let plan = self.probe(probe.target, audience, literal, probe.probe_limit);
            encoded += plan.encoded_response_bytes() as u128;
            if encoded > u128::from(output_limit) {
                return Err(SubstringPlanBatchError::OutputLimit {
                    attempted: encoded,
                    limit: output_limit,
                });
            }
            push(&mut plans, plan)?;
        }
        Ok(plans)
    }

    /// Select one occurrence and report its exact match offsets in order,
    /// including overlaps. An empty literal matches every byte boundary.
    /// An excluded or incomplete occurrence emits no offsets.
    ///
    /// # Errors
    /// Returns the allocator's refusal for the exact matcher's prefix table.
    pub fn search(
        &self,
        target: SubstringTarget,
        audience: &[u8],
        literal: &[u8],
        probe_limit: u64,
        emit: impl FnMut(u64),
    ) -> Result<SubstringSearch, TryReserveError> {
        self.search_observed(target, audience, literal, probe_limit, emit, |_| {})
    }

    /// Scan a caller-authorized logical stream of exact occurrences in order.
    ///
    /// Matches include overlaps and may cross any number of joins. Repeated
    /// targets contribute their bytes at each logical position. An empty
    /// literal matches every byte boundary. The stream consists only of the
    /// supplied targets.
    ///
    /// Returns the number of decoded bytes inspected, or `None` for a
    /// mismatched audience or unavailable target. The read resolves all
    /// targets before emitting any match. A unit's filter applies only to
    /// matches within that unit.
    ///
    /// # Errors
    /// Returns an allocation refusal for the resolved bodies or matcher.
    pub fn search_joined(
        &self,
        targets: &[SubstringTarget],
        audience: &[u8],
        literal: &[u8],
        mut emit: impl FnMut(u128),
    ) -> Result<Option<u128>, TryReserveError> {
        let result = self.search_joined_visiting(targets, audience, literal, |event| {
            if let SubstringVisit::Match(offset) = event {
                emit(offset);
            }
            ControlFlow::<Infallible>::Continue(())
        })?;
        Ok(match result {
            ControlFlow::Continue(coverage) => coverage,
            ControlFlow::Break(never) => match never {},
        })
    }

    /// Search a joined stream, allowing the visitor to stop before inspecting
    /// the decoded bytes or on the first offset it cannot accept.
    ///
    /// The search resolves every exact occurrence under the read's audience
    /// before visiting bytes or offsets. Missing occurrences yield
    /// `Continue(None)`. A complete search returns its inspected byte count,
    /// which is zero for an empty or longer-than-stream literal. On a visitor
    /// stop the result carries the visitor's value without a coverage claim.
    ///
    /// # Errors
    /// Returns allocation refusals for occurrence references or matcher state.
    pub fn search_joined_visiting<B>(
        &self,
        targets: &[SubstringTarget],
        audience: &[u8],
        literal: &[u8],
        mut visit: impl FnMut(SubstringVisit<u128>) -> ControlFlow<B>,
    ) -> Result<ControlFlow<B, Option<u128>>, TryReserveError> {
        if audience != self.audience {
            return Ok(ControlFlow::Continue(None));
        }
        let mut bodies = Vec::new();
        bodies.try_reserve_exact(targets.len())?;
        let mut length = 0;
        for &target in targets {
            let Some(bytes) = self
                .occurrence(target)
                .and_then(|record| record.body.bytes(&self.blobs, &self.retained_units))
            else {
                return Ok(ControlFlow::Continue(None));
            };
            length += bytes.len() as u128;
            bodies.push(bytes);
        }
        if literal.is_empty() {
            for boundary in 0..=length {
                if let ControlFlow::Break(reason) = visit(SubstringVisit::Match(boundary)) {
                    return Ok(ControlFlow::Break(reason));
                }
            }
            return Ok(ControlFlow::Continue(Some(0)));
        }
        let needle_length = literal.len() as u128;
        if needle_length > length {
            return Ok(ControlFlow::Continue(Some(0)));
        }
        if let ControlFlow::Break(reason) = visit(SubstringVisit::Body(length)) {
            return Ok(ControlFlow::Break(reason));
        }
        let mut matcher = Matcher::new(literal)?;
        let mut base = 0;
        for bytes in bodies {
            if let ControlFlow::Break(reason) = matcher.visit_ends(bytes, |end| {
                visit(SubstringVisit::Match(base + end as u128 - needle_length))
            }) {
                return Ok(ControlFlow::Break(reason));
            }
            base += bytes.len() as u128;
        }
        Ok(ControlFlow::Continue(Some(base)))
    }

    fn search_observed(
        &self,
        target: SubstringTarget,
        audience: &[u8],
        literal: &[u8],
        probe_limit: u64,
        mut emit: impl FnMut(u64),
        mut body_access: impl FnMut(u64),
    ) -> Result<SubstringSearch, TryReserveError> {
        let result = self.search_visiting(target, audience, literal, probe_limit, |event| {
            match event {
                SubstringVisit::Body(bytes) => body_access(bytes),
                SubstringVisit::Match(offset) => emit(offset),
            }
            ControlFlow::<Infallible>::Continue(())
        })?;
        Ok(match result {
            ControlFlow::Continue(result) => result,
            ControlFlow::Break(never) => match never {},
        })
    }

    /// Search one occurrence and let the visitor stop before a body scan or
    /// at a match. Stopping returns the visitor's value without coverage.
    /// An excluded or unavailable occurrence does not visit its body.
    ///
    /// # Errors
    /// Returns the allocator's refusal for the exact matcher's prefix table.
    pub fn search_visiting<B>(
        &self,
        target: SubstringTarget,
        audience: &[u8],
        literal: &[u8],
        probe_limit: u64,
        mut visit: impl FnMut(SubstringVisit) -> ControlFlow<B>,
    ) -> Result<ControlFlow<B, SubstringSearch>, TryReserveError> {
        let (plan, occurrence) = self.select(target, audience, literal, probe_limit);
        let coverage = if plan.decision == SubstringDecision::Exclude {
            SubstringCoverage::Excluded
        } else if let Some(bytes) =
            occurrence.and_then(|record| record.body.bytes(&self.blobs, &self.retained_units))
        {
            let body_bytes = bytes.len() as u64;
            if let ControlFlow::Break(reason) = visit(SubstringVisit::Body(body_bytes)) {
                return Ok(ControlFlow::Break(reason));
            }
            if let ControlFlow::Break(reason) = visit_matches(bytes, literal, |offset| {
                visit(SubstringVisit::Match(offset))
            })? {
                return Ok(ControlFlow::Break(reason));
            }
            SubstringCoverage::Scanned { body_bytes }
        } else {
            SubstringCoverage::Incomplete
        };
        Ok(ControlFlow::Continue(SubstringSearch { plan, coverage }))
    }

    fn select(
        &self,
        target: SubstringTarget,
        audience: &[u8],
        literal: &[u8],
        probe_limit: u64,
    ) -> (SubstringPlan, Option<&UnitOccurrence<'a>>) {
        let mut plan = SubstringPlan {
            decision: SubstringDecision::Unknown,
            target,
            index_id: None,
            signer: None,
        };
        if audience != self.audience {
            return (plan, None);
        }
        let occurrence = self.occurrence(target);
        if literal.len() < 3
            || literal.len() as u64 > self.literal_limit
            || literal_probe_work(literal.len()) > u128::from(probe_limit)
        {
            return (plan, occurrence);
        }
        if let Some(index) = occurrence.and_then(|record| record.index.as_ref())
            && let Some(present) = payload_holds_unit(index.payload, literal)
        {
            plan.index_id = Some(index.identifier);
            if present {
                plan.decision = SubstringDecision::Possible;
            } else if index.attested && index.signer.is_some() {
                plan.decision = SubstringDecision::Exclude;
                plan.signer = index.signer;
            }
        }
        (plan, occurrence)
    }

    fn occurrence(&self, target: SubstringTarget) -> Option<&UnitOccurrence<'a>> {
        locate_occurrence(
            &self.occurrences,
            target.segment,
            target.position,
            target.member,
        )
        .map(|at| &self.occurrences[at])
        .filter(|occurrence| occurrence.target == target)
    }
}

/// Advance a Knuth–Morris–Pratt state in a nonempty literal.
fn advance(literal: &[u8], prefixes: &[usize], mut matched: usize, byte: u8) -> usize {
    while matched != 0 && literal[matched] != byte {
        matched = prefixes[matched - 1];
    }
    matched + usize::from(literal[matched] == byte)
}

fn visit_matches<B>(
    body: &[u8],
    literal: &[u8],
    mut emit: impl FnMut(u64) -> ControlFlow<B>,
) -> Result<ControlFlow<B>, TryReserveError> {
    if literal.is_empty() {
        for boundary in 0..=body.len() {
            if let ControlFlow::Break(reason) = emit(boundary as u64) {
                return Ok(ControlFlow::Break(reason));
            }
        }
        return Ok(ControlFlow::Continue(()));
    }
    if literal.len() > body.len() {
        return Ok(ControlFlow::Continue(()));
    }
    Ok(Matcher::new(literal)?.visit_ends(body, |end| emit((end - literal.len()) as u64)))
}

struct Matcher<'a> {
    literal: &'a [u8],
    prefixes: Vec<usize>,
    matched: usize,
}

impl<'a> Matcher<'a> {
    /// The caller handles the empty literal before constructing the matcher.
    fn new(literal: &'a [u8]) -> Result<Self, TryReserveError> {
        let mut prefixes = Vec::new();
        prefixes.try_reserve_exact(literal.len())?;
        prefixes.push(0);
        let mut matched = 0;
        for &byte in &literal[1..] {
            matched = advance(literal, &prefixes, matched, byte);
            prefixes.push(matched);
        }
        Ok(Self {
            literal,
            prefixes,
            matched: 0,
        })
    }

    fn visit_ends<B>(
        &mut self,
        body: &[u8],
        mut emit: impl FnMut(usize) -> ControlFlow<B>,
    ) -> ControlFlow<B> {
        for (offset, &byte) in body.iter().enumerate() {
            self.matched = advance(self.literal, &self.prefixes, self.matched, byte);
            if self.matched == self.literal.len() {
                emit(offset + 1)?;
                self.matched = self.prefixes[self.matched - 1];
            }
        }
        ControlFlow::Continue(())
    }
}

#[derive(Debug)]
struct IndexEvidence<'a> {
    position: u64,
    identifier: Digest,
    payload: &'a [u8],
    attested: bool,
    signer: Option<Digest>,
}

#[derive(Debug)]
struct UnitOccurrence<'a> {
    target: SubstringTarget,
    body: BodyLocation,
    index: Option<IndexEvidence<'a>>,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum BodyLocation {
    Blob(usize),
    Retained(usize),
}

impl BodyLocation {
    fn bytes<'b>(
        self,
        blobs: &'b [VerifiedBlob<'_>],
        retained_units: &'b [Cow<'_, [u8]>],
    ) -> Option<&'b [u8]> {
        let bytes = match self {
            Self::Blob(index) => blobs.get(index).map(|blob| blob.bytes.as_ref()),
            Self::Retained(index) => retained_units.get(index).map(Cow::as_ref),
        };
        #[cfg(test)]
        if let Some(body) = bytes {
            let counter = &crate::v2::frame::BODY_BYTES;
            counter.set(counter.get() + body.len() as u64);
        }
        bytes
    }
}

fn locate_occurrence(
    occurrences: &[UnitOccurrence<'_>],
    segment: u64,
    position: u64,
    member: Option<u64>,
) -> Option<usize> {
    occurrences
        .binary_search_by_key(&(segment, position, member), |record| {
            (
                record.target.segment,
                record.target.position,
                record.target.member,
            )
        })
        .ok()
}

/// One record per verified clear unit occurrence and at most one filter per record.
/// The whole read charges the decoded bodies, and charges each index item
/// and its plain payload before retaining the borrowed filter bytes.
#[derive(Debug, Default)]
pub(in crate::v2) struct Substrings<'a> {
    occurrences: Vec<UnitOccurrence<'a>>,
    retained_units: Vec<Cow<'a, [u8]>>,
}

impl<'a> Substrings<'a> {
    pub(super) fn record(
        &mut self,
        target: SubstringTarget,
        body: BodyLocation,
    ) -> Result<(), TryReserveError> {
        push(
            &mut self.occurrences,
            UnitOccurrence {
                target,
                body,
                index: None,
            },
        )
    }

    pub(in crate::v2) fn record_retained_unit(
        &mut self,
        target: SubstringTarget,
        bytes: Cow<'a, [u8]>,
    ) -> Result<usize, TryReserveError> {
        let index = self.retained_units.len();
        push(&mut self.retained_units, bytes)?;
        self.record(target, BodyLocation::Retained(index))?;
        Ok(index)
    }

    pub(super) fn reuse_chunk(
        &mut self,
        target: SubstringTarget,
        bytes: &[u8],
        existing: &Unit<'_>,
    ) -> Result<bool, TryReserveError> {
        if let Unit::ObservedChunk(index) = *existing
            && self.retained_units[index].as_ref() == bytes
        {
            self.record(target, BodyLocation::Retained(index))?;
            return Ok(true);
        }
        Ok(false)
    }

    // Both streams ascend by segment. A current segment can supply exact
    // bytes even when the complete image cannot authorize any index.
    pub(in crate::v2) fn scans_only(&mut self, current: impl Iterator<Item = u64>) {
        let mut current = current.peekable();
        self.occurrences.retain_mut(|record| {
            let segment = record.target.segment;
            while current.next_if(|ordinal| *ordinal < segment).is_some() {}
            record.index = None;
            current.peek() == Some(&segment)
        });
    }

    pub(super) fn authorize(&mut self, signatures: &[FrameSignatures]) {
        // Admission orders a segment's indexes by target position.
        authorize_prefixes(
            self.occurrences.iter_mut().filter_map(|record| {
                record
                    .index
                    .as_mut()
                    .map(|index| (record.target.segment, index.position, &mut index.signer))
            }),
            signatures,
        );
    }

    pub(in crate::v2) fn record_index(
        &mut self,
        target: SubstringTarget,
        position: u64,
        identifier: Digest,
        payload: &'a [u8],
        attested: bool,
    ) {
        if let Some(at) = locate_occurrence(
            &self.occurrences,
            target.segment,
            target.position,
            target.member,
        ) && self.occurrences[at].target == target
        {
            self.occurrences[at].index = Some(IndexEvidence {
                position,
                identifier,
                payload,
                attested,
                signer: None,
            });
        }
    }
}

impl<'a> GraphReader<'a, '_> {
    pub(super) fn unit_bytes<'b>(&'b self, unit: &'b Unit<'_>) -> Option<&'b [u8]> {
        match unit {
            Unit::Blob(index) => self.graph.blobs.get(*index).map(|blob| blob.bytes.as_ref()),
            Unit::Chunk(bytes) => Some(bytes.as_ref()),
            Unit::ObservedChunk(index) => self
                .graph
                .substrings
                .as_ref()?
                .retained_units
                .get(*index)
                .map(Cow::as_ref),
        }
    }

    pub(super) fn compare_string_index(
        &mut self,
        content: Fields<'_>,
        payload: &'a [u8],
        (offset, position, identifier): (usize, u64, Option<Digest>),
        segment: &Segment<'a>,
    ) -> Result<(), ReadFailure> {
        let mut exact = None;
        let claim = compare_string_index_frame(
            &segment.summary_store,
            content,
            payload,
            position,
            |claim, digest| {
                if let Some(read) = &self.graph.substrings
                    && let Some(at) = locate_occurrence(
                        &read.occurrences,
                        segment.file_ordinal,
                        claim.target,
                        claim.member,
                    )
                {
                    exact = Some((at, claim.attested));
                    return read.occurrences[at]
                        .body
                        .bytes(&self.graph.blobs, &read.retained_units);
                }
                self.unit_bytes(segment.units.get(digest)?)
            },
        );
        if claim == Some(SummaryClaim::Contradicted) {
            self.graph
                .record_content_finding(offset, FrameRecordFinding::StringIndex)?;
        }
        if claim == Some(SummaryClaim::Verified)
            && let Some((at, attested)) = exact
            && let Some(identifier) = identifier
            && let Some(read) = &mut self.graph.substrings
        {
            read.occurrences[at].index = Some(IndexEvidence {
                position,
                identifier,
                payload,
                attested,
                signer: None,
            });
        }
        Ok(())
    }
}
