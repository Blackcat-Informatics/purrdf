// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The retained evidence of an admitted `summary` and the sparse selection by
//! attested summary (P7 §3.9a, P7-78a).
//!
//! Selection reuses what the read established: the admitted entries, the
//! comparison outcome and the signature results. It reads no input and
//! verifies no signature.

use core::ops::Range;
use std::{borrow::Cow, collections::TryReserveError};

use super::compare::{Outcome, present};
use super::{Entries, Typed};
use crate::v2::FrameSignatures;
use crate::v2::rdf::{RdfFold, SegmentDictionary, Term};
use crate::v2::summary::{MEMBERSHIP, TermKey, VALUE_RANGE, datatype};
use crate::v2::{SummaryBound, SummaryClaim};

/// The `summary_law` code of `exclusion_attested`.
const EXCLUSION_ATTESTED: u64 = 2;

/// The value range of an admitted summary, with the predicate it names.
#[derive(Clone, Debug)]
struct RangeEvidence {
    /// The predicate IRI, when the segment defines it as one.
    predicate: Option<String>,
    kind: u64,
    min: Typed,
    max: Typed,
    attested: bool,
    claim: SummaryClaim,
}

/// The membership filter of an admitted summary.
#[derive(Clone, Debug)]
struct MembershipEvidence {
    bits: u64,
    hashes: u64,
    seed: [u8; 8],
    filter: Range<usize>,
    attested: bool,
    claim: SummaryClaim,
}

/// An admitted summary and what the reader found comparing it with the rows
/// it covers.
#[derive(Clone, Debug)]
pub struct SummaryEvidence<'a> {
    segment: u64,
    position: u64,
    first: u64,
    count: u64,
    identifier: Option<[u8; 32]>,
    range: Option<RangeEvidence>,
    membership: Option<(MembershipEvidence, Cow<'a, [u8]>)>,
    signer: Option<[u8; 32]>,
    complete_read: bool,
}

pub(in crate::v2) struct EvidenceEntries {
    range: Option<RangeEvidence>,
    membership: Option<MembershipEvidence>,
}

impl EvidenceEntries {
    pub(in crate::v2) fn new(
        entries: &Entries<'_>,
        payload: &[u8],
        outcome: Outcome,
        fold: &RdfFold,
        dictionary: &SegmentDictionary,
    ) -> Result<Self, TryReserveError> {
        let range = match (entries.range.as_ref(), outcome.range) {
            (Some(entry), Some(claim)) => {
                let predicate = match dictionary
                    .readable_term(entry.predicate)
                    .and_then(|term| fold.term(term))
                {
                    Some(Term::Iri(text)) => {
                        let mut predicate = String::new();
                        predicate.try_reserve_exact(text.len())?;
                        predicate.push_str(text);
                        Some(predicate)
                    }
                    _ => None,
                };
                Some(RangeEvidence {
                    predicate,
                    kind: entry.kind,
                    min: entry.min,
                    max: entry.max,
                    attested: entry.law == EXCLUSION_ATTESTED,
                    claim,
                })
            }
            _ => None,
        };
        let membership = match (entries.membership.as_ref(), outcome.membership) {
            (Some(entry), Some(claim)) => {
                // The entry's filter is a subslice of the verified payload.
                let start = entry.filter.as_ptr().addr() - payload.as_ptr().addr();
                Some(MembershipEvidence {
                    bits: entry.bits,
                    hashes: entry.hashes,
                    seed: entry.seed,
                    filter: start..start + entry.filter.len(),
                    attested: entry.law == EXCLUSION_ATTESTED,
                    claim,
                })
            }
            _ => None,
        };
        Ok(Self { range, membership })
    }
}

impl<'a> SummaryEvidence<'a> {
    pub(in crate::v2) fn new(
        (segment, position, identifier): (u64, u64, Option<[u8; 32]>),
        (first, count): (u64, u64),
        entries: EvidenceEntries,
        payload: Cow<'a, [u8]>,
    ) -> Self {
        Self {
            segment,
            position,
            first,
            count,
            identifier,
            range: entries.range,
            membership: entries.membership.map(|entry| (entry, payload)),
            signer: None,
            complete_read: false,
        }
    }

    /// The file-relative ordinal of the segment holding the summary.
    #[must_use]
    pub const fn segment(&self) -> u64 {
        self.segment
    }

    /// The effective identifier of the summary frame, when it has one.
    #[must_use]
    pub const fn identifier(&self) -> Option<[u8; 32]> {
        self.identifier
    }

    /// The first covered ordinary frame and the number of covered frames.
    #[must_use]
    pub const fn interval(&self) -> (u64, u64) {
        (self.first, self.count)
    }

    /// The comparison outcome of the value range entry, if the summary has one.
    #[must_use]
    pub fn range_claim(&self) -> Option<SummaryClaim> {
        self.range.as_ref().map(|entry| entry.claim)
    }

    /// The comparison outcome of the membership entry, if the summary has one.
    #[must_use]
    pub fn membership_claim(&self) -> Option<SummaryClaim> {
        self.membership.as_ref().map(|(entry, _)| entry.claim)
    }
}

/// What a selection asks of a summary.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub enum SummaryTest<'a> {
    /// Scan all candidate frames when no supported test can be formed.
    FullScan,
    /// Quads of one predicate IRI whose inline typed objects lie in the closed
    /// interval from `low` through `high`, both of one supported kind.
    Range {
        /// The predicate IRI.
        predicate: &'a str,
        /// The least object value.
        low: SummaryBound,
        /// The greatest object value.
        high: SummaryBound,
    },
    /// Row occurrences of one top-level term other than a blank node.
    /// IRI, lexical and language texts use GTS bytewise identity.
    Term(TermKey<'a>),
    /// Row occurrences of a blank node, by the ordinal of its segment and its
    /// label.
    Blank {
        /// The file-relative ordinal of the segment that owns the label.
        segment: u64,
        /// The blank node label.
        label: &'a [u8],
    },
}

/// The plan of a selection: `[exclude, first_frame, frame_count, kind,
/// summary_id, signer]` of P7-78a.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SummaryPlan {
    /// The covered row frames are excluded from the scan.
    pub exclude: bool,
    /// The first covered ordinary frame in the summary's segment.
    pub first_frame: u64,
    /// The number of covered ordinary frames.
    pub frame_count: u64,
    /// The `summary_kind`: 1 for a value range, 2 for a membership filter.
    pub kind: u64,
    /// The effective identifier of the summary.
    pub summary_id: Option<[u8; 32]>,
    /// The key identifier of the signature that authorizes an exclusion.
    pub signer: Option<[u8; 32]>,
}

/// The selection plan for one summary of a GTS file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SummarySelection {
    /// The zero-based file-relative ordinal of the segment that owns the plan.
    pub segment: u64,
    /// The plan whose ordinary positions are relative to that segment.
    pub plan: SummaryPlan,
}

impl SummaryPlan {
    /// Whether the scan skips the row frame at ordinary position `position`:
    /// an exclusion that covers it.
    #[must_use]
    pub const fn skips(&self, position: u64) -> bool {
        self.exclude
            && position >= self.first_frame
            && position - self.first_frame < self.frame_count
    }

    /// The plan of a full scan.
    pub const FULL_SCAN: Self = Self {
        exclude: false,
        first_frame: 0,
        frame_count: 0,
        kind: 0,
        summary_id: None,
        signer: None,
    };
}

impl SummaryEvidence<'_> {
    /// Select the covered frames of this summary for `test` (P7-78a).
    ///
    /// Apply the plan only to the segment of the immutable object that
    /// produced this evidence. Only a signature authenticated by that read
    /// can authorize an exclusion. Every input that does not apply yields
    /// [`SummaryPlan::FULL_SCAN`]: an unsupported or mixed-kind range, an
    /// unordered range, a foreign blank node, or an entry of another kind.
    #[must_use]
    pub fn select(&self, test: &SummaryTest<'_>) -> SummaryPlan {
        if !self.complete_read {
            return SummaryPlan::FULL_SCAN;
        }
        let Some((kind, attested, claim, negative)) = self.judge(test) else {
            return SummaryPlan::FULL_SCAN;
        };
        if claim == SummaryClaim::Contradicted {
            return SummaryPlan::FULL_SCAN;
        }
        let matched = SummaryPlan {
            exclude: false,
            first_frame: self.first,
            frame_count: self.count,
            kind,
            summary_id: self.identifier,
            signer: None,
        };
        if !(attested && claim == SummaryClaim::Verified && negative) {
            return matched;
        }
        let (Some(signer), Some(_)) = (self.signer, self.identifier) else {
            return matched;
        };
        SummaryPlan {
            exclude: true,
            signer: Some(signer),
            ..matched
        }
    }

    /// The entry kind, its attestation and claim, and whether the test is
    /// negative against it. `None` is a full scan.
    fn judge(&self, test: &SummaryTest<'_>) -> Option<(u64, bool, SummaryClaim, bool)> {
        match *test {
            SummaryTest::FullScan => None,
            SummaryTest::Range {
                predicate,
                low,
                high,
            } => {
                let entry = self.range.as_ref()?;
                let (low, high) = (Typed::try_from(low).ok()?, Typed::try_from(high).ok()?);
                if low.kind() != high.kind() || high < low {
                    return None;
                }
                if entry.predicate.as_deref() != Some(predicate)
                    || datatype(low.kind()).is_none()
                    || low.kind() != entry.kind
                {
                    return None;
                }
                let disjoint = high < entry.min || low > entry.max;
                Some((VALUE_RANGE, entry.attested, entry.claim, disjoint))
            }
            SummaryTest::Term(TermKey::Blank(_)) => None,
            SummaryTest::Term(key) => {
                let (entry, payload) = self.membership.as_ref()?;
                Some((
                    MEMBERSHIP,
                    entry.attested,
                    entry.claim,
                    Self::absent(entry, payload, &key),
                ))
            }
            SummaryTest::Blank { segment, label } => {
                if segment != self.segment {
                    return None;
                }
                let (entry, payload) = self.membership.as_ref()?;
                Some((
                    MEMBERSHIP,
                    entry.attested,
                    entry.claim,
                    Self::absent(entry, payload, &TermKey::Blank(label)),
                ))
            }
        }
    }

    fn absent(entry: &MembershipEvidence, payload: &[u8], key: &TermKey<'_>) -> bool {
        let borrowed = super::MembershipEntry {
            law: 0,
            bits: entry.bits,
            hashes: entry.hashes,
            seed: entry.seed,
            filter: &payload[entry.filter.clone()],
        };
        !present(&borrowed, &key.digest())
    }

    /// Bind each summary to the first authenticated signature of the same
    /// completed read that covers the prefix through it. Both inputs are in
    /// file order. A check that cannot cover a summary also cannot cover any
    /// later summary, so each check is advanced at most once.
    pub(in crate::v2) fn authorize(summaries: &mut [Self], signatures: &[FrameSignatures]) {
        let mut checks = signatures
            .iter()
            .flat_map(|frame| frame.checks.iter().map(move |check| (frame.segment, check)))
            .peekable();
        for summary in summaries {
            summary.complete_read = true;
            while let Some(&(segment, check)) = checks.peek() {
                if segment > summary.segment {
                    break;
                }
                if segment == summary.segment
                    && check.authenticated
                    && check.coverage_first == 0
                    && check.coverage_end > summary.position
                {
                    summary.signer = Some(check.key_id);
                    break;
                }
                checks.next();
            }
        }
    }
}

impl TryFrom<SummaryBound> for Typed {
    type Error = ();

    fn try_from(bound: SummaryBound) -> Result<Self, Self::Error> {
        Ok(match bound {
            SummaryBound::Boolean(value) => Self::Boolean(value),
            SummaryBound::Unsigned(value) => Self::Unsigned(value),
            SummaryBound::Integer(value)
                if (-(i128::from(u64::MAX)) - 1..=i128::from(u64::MAX)).contains(&value) =>
            {
                Self::Integer(value)
            }
            SummaryBound::Time {
                seconds,
                nanoseconds,
            } if (super::SECONDS.0..=super::SECONDS.1).contains(&i128::from(seconds))
                && u64::from(nanoseconds) < super::NANOSECONDS =>
            {
                Self::Time(i128::from(seconds), u64::from(nanoseconds))
            }
            _ => return Err(()),
        })
    }
}

/// The ordinary position that identifies a summary within its segment.
impl SummaryEvidence<'_> {
    /// The ordinary position of the summary frame.
    #[must_use]
    pub const fn position(&self) -> u64 {
        self.position
    }
}

impl<'a> crate::v2::RdfGraph<'a> {
    /// The admitted summaries and their comparison outcomes in file order.
    #[must_use]
    pub fn summaries(&self) -> &[SummaryEvidence<'a>] {
        &self.summaries
    }

    /// Select the covered frames of the admitted summary in `segment` whose
    /// effective identifier is `summary_id` for `test` (P7-78a), with the
    /// signature results of this read. The plan applies to `segment`. An
    /// absent segment or identifier gives [`SummaryPlan::FULL_SCAN`].
    #[must_use]
    pub fn select_summary(
        &self,
        segment: u64,
        summary_id: &[u8; 32],
        test: &SummaryTest<'_>,
    ) -> SummaryPlan {
        self.summaries()
            .iter()
            .find(|summary| {
                summary.segment() == segment && summary.identifier.as_ref() == Some(summary_id)
            })
            .map_or(SummaryPlan::FULL_SCAN, |summary| summary.select(test))
    }
}

/// Select the covered frames of every admitted summary of `bytes` for `test`
/// (P7-78a), in file order.
///
/// One read of the exact bytes establishes the evidence, with the keys and
/// trust of `signatures` and the charges of the whole read. The result holds
/// one selection per admitted summary, each scoped to its segment. The plan
/// is [`SummaryPlan::FULL_SCAN`] where the test does not apply. A file with no
/// admitted summary or of an earlier generation gives an empty result.
///
/// Forward readers report comparison outcomes in
/// [`crate::v2::forward::FrameFindings`]. This selection entry point obtains
/// its evidence from a whole read.
///
/// # Errors
/// Returns the read's refusal, with its byte position.
#[expect(
    clippy::result_large_err,
    reason = "preserve native failure data without allocating on the refusal path"
)]
pub fn select_summaries(
    bytes: &[u8],
    capacity: crate::v2::ReadCapacity,
    signatures: &crate::v2::SignatureInputs<'_>,
    test: &SummaryTest<'_>,
) -> Result<Vec<SummarySelection>, crate::v2::ReadError> {
    let crate::v2::ReadGraph::Second(graph) =
        crate::v2::read_with_signature_inputs(bytes, capacity, signatures)?
    else {
        return Ok(Vec::new());
    };
    let mut plans = Vec::new();
    for summary in graph.summaries() {
        plans.try_reserve(1).map_err(|error| crate::v2::ReadError {
            offset: 0,
            failure: error.into(),
        })?;
        plans.push(SummarySelection {
            segment: summary.segment(),
            plan: summary.select(test),
        });
    }
    Ok(plans)
}
