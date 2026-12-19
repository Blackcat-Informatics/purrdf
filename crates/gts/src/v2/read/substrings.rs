// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Exact-occurrence substring selection following a whole GTS read.

use std::collections::TryReserveError;

use purrdf_lex::allocation::try_boxed;

use super::{
    GraphReader, InitialReadEvidence, Segment, Unit, VerifiedBlob, read_with_observations,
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

#[cfg(test)]
mod tests;

/// Exact location and name of one substring-search occurrence (P7 §3.9b).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SubstringTarget {
    /// File-relative segment ordinal.
    pub segment: u64,
    /// Ordinary frame position within the segment.
    pub position: u64,
    /// Member position, absent for a direct blob.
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

/// Substring evidence owned by one completed, immutable whole read.
///
/// Verified direct blobs and blob members of clear packs expose exact bodies.
/// The reader retains their decoded bytes once during the whole read.
/// Selection cannot switch to another input or accept a replacement body.
/// The caller authenticates the audience whose opaque label it supplies.
pub struct WholeSubstringRead<'a> {
    audience: &'a [u8],
    literal_limit: u64,
    occurrences: Vec<BlobOccurrence<'a>>,
    blobs: Vec<VerifiedBlob<'a>>,
}

purrdf_hash::debug_non_exhaustive!(['a] WholeSubstringRead<'a> {});

impl<'a> WholeSubstringRead<'a> {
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
            literal_limit: limits.second_generation.payload.decoded_bytes_per_frame,
            occurrences: Vec::new(),
            blobs: Vec::new(),
        };
        let observations = InitialReadEvidence {
            substrings: true,
            ..InitialReadEvidence::default()
        };
        if let ReadGraph::Second(mut graph) =
            read_with_observations(bytes, limits, signatures, None, observations)?
            && let Some(substrings) = graph.substrings
        {
            checked.occurrences = substrings.blobs;
            let mut records = checked.occurrences.iter_mut().peekable();
            let mut original = 0;
            let mut retained = 0;
            graph.blobs.retain(|_| {
                let selected = records.next_if(|record| record.blob == original);
                original += 1;
                if let Some(record) = selected {
                    record.blob = retained;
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

    /// List the verified clear blob occurrences for the authorized audience.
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

    fn search_observed(
        &self,
        target: SubstringTarget,
        audience: &[u8],
        literal: &[u8],
        probe_limit: u64,
        emit: impl FnMut(u64),
        body_access: impl FnOnce(u64),
    ) -> Result<SubstringSearch, TryReserveError> {
        let (plan, occurrence) = self.select(target, audience, literal, probe_limit);
        let coverage = if plan.decision == SubstringDecision::Exclude {
            SubstringCoverage::Excluded
        } else if let Some(blob) = occurrence.and_then(|record| self.blobs.get(record.blob)) {
            let bytes = blob.bytes.as_ref();
            let body_bytes = bytes.len() as u64;
            body_access(body_bytes);
            visit_matches(bytes, literal, emit)?;
            SubstringCoverage::Scanned { body_bytes }
        } else {
            SubstringCoverage::Incomplete
        };
        Ok(SubstringSearch { plan, coverage })
    }

    fn select(
        &self,
        target: SubstringTarget,
        audience: &[u8],
        literal: &[u8],
        probe_limit: u64,
    ) -> (SubstringPlan, Option<&BlobOccurrence<'a>>) {
        let mut plan = SubstringPlan {
            decision: SubstringDecision::Unknown,
            target,
            index_id: None,
            signer: None,
        };
        if audience != self.audience {
            return (plan, None);
        }
        let occurrence = locate_blob(
            &self.occurrences,
            target.segment,
            target.position,
            target.member,
        )
        .map(|at| &self.occurrences[at])
        .filter(|occurrence| occurrence.target == target);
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
}

/// Advance a Knuth–Morris–Pratt state in a nonempty literal.
fn advance(literal: &[u8], prefixes: &[usize], mut matched: usize, byte: u8) -> usize {
    while matched != 0 && literal[matched] != byte {
        matched = prefixes[matched - 1];
    }
    matched + usize::from(literal[matched] == byte)
}

fn visit_matches(
    body: &[u8],
    literal: &[u8],
    mut emit: impl FnMut(u64),
) -> Result<(), TryReserveError> {
    let [_, tail @ ..] = literal else {
        for boundary in 0..=body.len() {
            emit(boundary as u64);
        }
        return Ok(());
    };
    if literal.len() > body.len() {
        return Ok(());
    }
    let mut prefixes = Vec::new();
    prefixes.try_reserve_exact(literal.len())?;
    prefixes.push(0);
    let mut matched = 0;
    for &byte in tail {
        matched = advance(literal, &prefixes, matched, byte);
        prefixes.push(matched);
    }
    matched = 0;
    for (offset, &byte) in body.iter().enumerate() {
        matched = advance(literal, &prefixes, matched, byte);
        if matched == literal.len() {
            emit((offset + 1 - matched) as u64);
            matched = prefixes[matched - 1];
        }
    }
    Ok(())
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
struct BlobOccurrence<'a> {
    target: SubstringTarget,
    blob: usize,
    index: Option<IndexEvidence<'a>>,
}

fn locate_blob(
    blobs: &[BlobOccurrence<'_>],
    segment: u64,
    position: u64,
    member: Option<u64>,
) -> Option<usize> {
    blobs
        .binary_search_by_key(&(segment, position, member), |record| {
            (
                record.target.segment,
                record.target.position,
                record.target.member,
            )
        })
        .ok()
}

/// One record per verified clear blob occurrence and at most one filter per record.
/// The whole read charges the decoded bodies, and charges each index item
/// and its plain payload before retaining the borrowed filter bytes.
#[derive(Debug, Default)]
pub(super) struct Substrings<'a> {
    blobs: Vec<BlobOccurrence<'a>>,
}

impl Substrings<'_> {
    pub(super) fn record_blob(
        &mut self,
        segment: u64,
        position: u64,
        member: Option<u64>,
        name: ValueName,
        blob: usize,
    ) -> Result<(), TryReserveError> {
        push(
            &mut self.blobs,
            BlobOccurrence {
                target: SubstringTarget {
                    segment,
                    position,
                    member,
                    name,
                },
                blob,
                index: None,
            },
        )
    }

    pub(super) fn authorize(&mut self, signatures: &[FrameSignatures]) {
        // Admission orders a segment's indexes by target position.
        authorize_prefixes(
            self.blobs.iter_mut().filter_map(|record| {
                record
                    .index
                    .as_mut()
                    .map(|index| (record.target.segment, index.position, &mut index.signer))
            }),
            signatures,
        );
    }
}

impl<'a> GraphReader<'a, '_> {
    #[expect(
        clippy::result_large_err,
        reason = "preserve the native allocation cause without another allocation"
    )]
    pub(super) fn with_substrings(mut self, enabled: bool) -> Result<Self, ReadError> {
        if enabled {
            self.graph.substrings =
                Some(try_boxed(Substrings::default()).map_err(|error| ReadError {
                    offset: 0,
                    failure: error.into(),
                })?);
        }
        Ok(self)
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
                    && let Some(at) = locate_blob(
                        &read.blobs,
                        segment.file_ordinal,
                        claim.target,
                        claim.member,
                    )
                {
                    exact = Some((at, claim.attested));
                    return self
                        .graph
                        .blobs
                        .get(read.blobs[at].blob)
                        .map(|blob| blob.bytes.as_ref());
                }
                match segment.units.get(digest) {
                    Some(Unit::Blob(index)) => Some(self.graph.blobs[*index].bytes.as_ref()),
                    Some(Unit::Chunk(bytes)) => Some(bytes.as_ref()),
                    None => None,
                }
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
            read.blobs[at].index = Some(IndexEvidence {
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
