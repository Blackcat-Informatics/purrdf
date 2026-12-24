// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use core::num::NonZeroU64;
use core::ops::Range;
use std::collections::TryReserveError;

use crate::FastMap;

use super::canonical::{CanonicalLabellingCheck, CanonicalStructureCheck};
use super::fields::push;
use super::link::FrameClass;
use super::parity::SPAN_BYTES;
use super::{FrameType, Profile, RdfGraph, ReadError, TermId, Visibility};

pub(in crate::v2) mod container;
pub(in crate::v2) mod files;
pub(in crate::v2) mod roll_set;
pub use container::{ContainerCheck, ContainerListing};
pub use files::{FilePermission, FilesCheck, FilesEntry, Kind as FileKind};
pub use roll_set::RollSetCheck;

pub(super) fn slot<K: Eq + std::hash::Hash + Copy, V: Default>(
    map: &mut FastMap<K, V>,
    key: K,
) -> Result<&mut V, TryReserveError> {
    if !map.contains_key(&key) {
        map.try_reserve(1)?;
    }
    Ok(map.entry(key).or_default())
}

/// Profile vocabulary lookups over occurrences in fold order.
pub(super) trait PropertyValues<P> {
    fn objects(&self, property: P) -> impl Iterator<Item = TermId> + '_;
    fn one(&self, property: P) -> Option<TermId>;
    fn count(&self, property: P) -> usize;
}

impl<P: Copy + Eq> PropertyValues<P> for [(P, TermId)] {
    fn objects(&self, property: P) -> impl Iterator<Item = TermId> + '_ {
        self.iter()
            .filter_map(move |&(key, value)| (key == property).then_some(value))
    }

    fn one(&self, property: P) -> Option<TermId> {
        let mut objects = self.objects(property);
        let first = objects.next()?;
        objects.next().is_none().then_some(first)
    }

    fn count(&self, property: P) -> usize {
        self.objects(property).count()
    }
}

pub(super) const DIST_SIZE_CEILING: u64 = 1 << 26;
const EVIDENCE_COMMIT_CADENCE: u64 = 1_024;
const EVIDENCE_ALGORITHM: u64 = 2;
pub(super) const COMMIT_CADENCE: u64 = 200;

/// A reader's supported prefix of one profile's numbered checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ProfileCapability {
    /// Profile whose checks the reader runs.
    pub profile: Profile,
    /// Highest numbered check run, including every lower-numbered check.
    pub checks: u8,
}

pub(super) const STREAM_CAPABILITY: ProfileCapability = ProfileCapability {
    profile: Profile::Stream,
    checks: 2,
};

/// Profile checks available to the ordinary whole-file reader.
pub const WHOLE_PROFILE_CAPABILITIES: &[ProfileCapability] = &[
    ProfileCapability {
        profile: Profile::Dist,
        checks: 5,
    },
    ProfileCapability {
        profile: Profile::Evidence,
        checks: 8,
    },
    STREAM_CAPABILITY,
    ProfileCapability {
        profile: Profile::Bundle,
        checks: 5,
    },
    ProfileCapability {
        profile: Profile::Files,
        checks: 11,
    },
    ProfileCapability {
        profile: Profile::Container,
        checks: 17,
    },
    ProfileCapability {
        profile: Profile::RollSet,
        checks: 6,
    },
];

/// Check numbers in the distribution-file profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
#[non_exhaustive]
pub enum DistributionCheck {
    /// The segment lacks a passing canonical claim.
    NotCanonical = 1,
    /// Another segment occurs in the file.
    NotAlone = 2,
    /// A frame's decoded length exceeds the profile ceiling.
    DecodedSize = 3,
    /// A stored envelope element exceeds the profile ceiling.
    StoredSize = 4,
    /// A frame uses a P8 keys or sealed type code.
    SealedFrame = 5,
}

impl DistributionCheck {
    /// The check's label in the distribution-file profile.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::NotCanonical => "dist_not_canonical",
            Self::NotAlone => "dist_not_alone",
            Self::DecodedSize => "dist_decoded_size",
            Self::StoredSize => "dist_stored_size",
            Self::SealedFrame => "dist_sealed_frame",
        }
    }
}

/// Check numbers in the signed-custody-chain profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
#[non_exhaustive]
pub enum EvidenceCheck {
    /// A later segment lacks checked lineage.
    Lineage = 1,
    /// A commit interval exceeds 1024 ordinary frames.
    CommitInterval = 2,
    /// Counted ordinary frames follow the committed prefix.
    UncommittedTail = 3,
    /// A commit has no signature result for the pinned algorithm.
    CommitUnsigned = 4,
    /// No pinned-algorithm signature on a commit authenticates.
    CommitUnauthenticated = 5,
    /// An ordinary frame has a signature result for another algorithm.
    SignatureAlgorithm = 6,
    /// A folded suppression frame does not authenticate.
    SuppressUnauthenticated = 7,
    /// The segment holds no valid commit.
    NoCommit = 8,
}

impl EvidenceCheck {
    /// The check's label in the signed-custody-chain profile.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Lineage => "evidence_lineage",
            Self::CommitInterval => "evidence_commit_interval",
            Self::UncommittedTail => "evidence_uncommitted_tail",
            Self::CommitUnsigned => "evidence_commit_unsigned",
            Self::CommitUnauthenticated => "evidence_commit_unauthenticated",
            Self::SignatureAlgorithm => "evidence_signature_algorithm",
            Self::SuppressUnauthenticated => "evidence_suppress_unauthenticated",
            Self::NoCommit => "evidence_no_commit",
        }
    }
}

/// Check numbers in the live event stream profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
#[non_exhaustive]
pub enum StreamCheck {
    /// More than 200 ordinary frames occur without a valid commit.
    CommitInterval = 1,
    /// A due full span lacks usable parity at its required item position.
    ParityMissing = 2,
}

impl StreamCheck {
    /// The check's label in the live event stream profile.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::CommitInterval => "stream_commit_interval",
            Self::ParityMissing => "stream_parity_missing",
        }
    }
}

/// Subject of a failed profile check.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[non_exhaustive]
pub enum ProfileCheck {
    /// Distribution-file profile.
    Distribution(DistributionCheck),
    /// Signed-custody-chain profile.
    Evidence(EvidenceCheck),
    /// Live event stream profile.
    Stream(StreamCheck),
    /// Nested-file profile.
    Bundle(super::BundleCheck),
    /// File tree profile.
    Files(FilesCheck),
    /// Container archive profile.
    Container(ContainerCheck),
    /// Catalogue of rolled segment files.
    RollSet(RollSetCheck),
}

impl ProfileCheck {
    /// Profile code in the subject of the finding.
    #[must_use]
    pub const fn profile(self) -> Profile {
        match self {
            Self::Distribution(_) => Profile::Dist,
            Self::Evidence(_) => Profile::Evidence,
            Self::Stream(_) => Profile::Stream,
            Self::Bundle(_) => Profile::Bundle,
            Self::Files(_) => Profile::Files,
            Self::Container(_) => Profile::Container,
            Self::RollSet(_) => Profile::RollSet,
        }
    }

    /// Number of the failed check within the declared profile.
    #[must_use]
    pub const fn number(self) -> u64 {
        match self {
            Self::Distribution(check) => check as u64,
            Self::Evidence(check) => check as u64,
            Self::Stream(check) => check as u64,
            Self::Bundle(check) => check as u64,
            Self::Files(check) => check as u64,
            Self::Container(check) => check as u64,
            Self::RollSet(check) => check as u64,
        }
    }
}

/// A failed numbered profile check.
///
/// A profile violation has no separate reason. Each check defines which of
/// the location and count fields it uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ProfileViolation {
    /// Zero-based segment ordinal in the file.
    pub segment: u64,
    /// Profile and numbered check that failed.
    pub check: ProfileCheck,
    /// Item position in the segment, starting at its opener, when present.
    pub position: Option<u64>,
    /// Byte offset, when the check reports a byte location.
    pub offset: Option<u64>,
    /// Byte length, when the check reports a byte extent.
    pub length: Option<u64>,
    /// Number of elements identified by the check, when present.
    pub count: Option<u64>,
}

impl ProfileViolation {
    const fn distribution(
        segment: u64,
        check: DistributionCheck,
        position: Option<u64>,
        count: Option<u64>,
    ) -> Self {
        Self {
            segment,
            check: ProfileCheck::Distribution(check),
            position,
            offset: None,
            length: None,
            count,
        }
    }

    const fn evidence(
        segment: u64,
        check: EvidenceCheck,
        position: Option<u64>,
        count: Option<u64>,
    ) -> Self {
        Self {
            segment,
            check: ProfileCheck::Evidence(check),
            position,
            offset: None,
            length: None,
            count,
        }
    }

    pub(super) const fn stream(
        segment: u64,
        check: StreamCheck,
        position: u64,
        count: u64,
    ) -> Self {
        Self {
            segment,
            check: ProfileCheck::Stream(check),
            position: Some(position),
            offset: None,
            length: None,
            count: Some(count),
        }
    }

    pub(super) const fn key(self) -> (u64, Option<u64>, ProfileCheck) {
        (self.segment, self.position, self.check)
    }
}

pub(super) const fn is_stream(profile: NonZeroU64) -> bool {
    profile.get() == Profile::Stream as u64
}

#[derive(Clone, Copy, Debug)]
pub(super) struct ProfileDeclaration {
    pub(super) segment: u64,
    pub(super) profile: Profile,
    pub(super) lineage_checked: bool,
    pub(super) canonical_claimed: bool,
}

pub(super) const fn implemented_whole(profile: NonZeroU64) -> Option<Profile> {
    match profile.get() {
        value if value == Profile::Dist as u64 => Some(Profile::Dist),
        value if value == Profile::Evidence as u64 => Some(Profile::Evidence),
        value if value == Profile::Bundle as u64 => Some(Profile::Bundle),
        value if value == Profile::Files as u64 => Some(Profile::Files),
        value if value == Profile::Container as u64 => Some(Profile::Container),
        value if value == Profile::RollSet as u64 => Some(Profile::RollSet),
        _ => None,
    }
}

#[expect(
    clippy::result_large_err,
    reason = "preserve native replay failures without allocating on the refusal path"
)]
pub(super) fn evaluate_whole(graph: &mut RdfGraph<'_>, offset: usize) -> Result<(), ReadError> {
    let storage = |error: TryReserveError| ReadError {
        offset,
        failure: error.into(),
    };
    let mut findings = std::mem::take(&mut graph.profile_violations);
    let segment_count = graph.segment_authentication.len() + graph.skipped_segments.len();
    for declaration in graph.profile_declarations.iter().copied() {
        match declaration.profile {
            Profile::Dist => {
                distribution(graph, declaration, segment_count, &mut findings).map_err(storage)?;
            }
            Profile::Evidence => evidence(graph, declaration, &mut findings).map_err(storage)?,
            _ => {}
        }
    }
    files::evaluate(graph, &mut findings).map_err(storage)?;
    container::evaluate(graph, &mut findings, offset)?;
    roll_set::evaluate(graph, &mut findings).map_err(storage)?;
    if graph.source_read_failure().is_none()
        && let Some(segment) = graph
            .profile_declarations
            .iter()
            .rev()
            .find(|declaration| declaration.profile == Profile::Evidence)
            .map(|declaration| declaration.segment)
    {
        let unauthenticated = match graph.visibility {
            Visibility::Complete {
                unauthenticated_suppress,
            }
            | Visibility::Incomplete {
                unauthenticated_suppress,
                ..
            } => unauthenticated_suppress,
        };
        if unauthenticated != 0 {
            push(
                &mut findings,
                ProfileViolation::evidence(
                    segment,
                    EvidenceCheck::SuppressUnauthenticated,
                    None,
                    Some(unauthenticated),
                ),
            )
            .map_err(storage)?;
        }
    }
    findings.sort_by_key(|finding| finding.key());
    graph.profile_violations = findings;
    Ok(())
}

fn distribution(
    graph: &RdfGraph<'_>,
    declaration: ProfileDeclaration,
    segment_count: usize,
    findings: &mut Vec<ProfileViolation>,
) -> Result<(), TryReserveError> {
    let canonical_failed = graph
        .read_labelling()
        .and_then(|report| {
            report
                .segments
                .binary_search_by_key(&declaration.segment, |result| result.segment)
                .ok()
                .map(|index| &report.segments[index])
        })
        .is_some_and(|result| {
            matches!(
                result.canonical.structure,
                CanonicalStructureCheck::Failed { .. }
            ) || matches!(
                result.canonical.labelling,
                CanonicalLabellingCheck::Failed { .. }
            )
        });
    if !declaration.canonical_claimed || canonical_failed {
        push(
            findings,
            ProfileViolation::distribution(
                declaration.segment,
                DistributionCheck::NotCanonical,
                None,
                None,
            ),
        )?;
    }
    if segment_count > 1 {
        push(
            findings,
            ProfileViolation::distribution(
                declaration.segment,
                DistributionCheck::NotAlone,
                None,
                Some(segment_count as u64),
            ),
        )?;
    }
    let first = graph
        .frame_wire
        .partition_point(|frame| frame.segment < declaration.segment);
    let end = graph
        .frame_wire
        .partition_point(|frame| frame.segment <= declaration.segment);
    for frame in &graph.frame_wire[first..end] {
        let Some(frame_type) = frame.frame_type else {
            continue;
        };
        let position = Some(frame.position as u64);
        if let Some(decoded) = frame
            .decoded_length
            .filter(|&length| length > DIST_SIZE_CEILING)
        {
            push(
                findings,
                ProfileViolation::distribution(
                    declaration.segment,
                    DistributionCheck::DecodedSize,
                    position,
                    Some(decoded),
                ),
            )?;
        }
        if let Some(stored) = [
            frame.profile.stored_payload_length,
            Some(frame.content_length),
            Some(frame.signatures_length),
        ]
        .into_iter()
        .flatten()
        .find(|&length| length > DIST_SIZE_CEILING)
        {
            push(
                findings,
                ProfileViolation::distribution(
                    declaration.segment,
                    DistributionCheck::StoredSize,
                    position,
                    Some(stored),
                ),
            )?;
        }
        if frame_type == FrameType::Keys as u64 || frame_type == FrameType::Sealed as u64 {
            push(
                findings,
                ProfileViolation::distribution(
                    declaration.segment,
                    DistributionCheck::SealedFrame,
                    position,
                    None,
                ),
            )?;
        }
    }
    Ok(())
}

fn evidence(
    graph: &RdfGraph<'_>,
    declaration: ProfileDeclaration,
    findings: &mut Vec<ProfileViolation>,
) -> Result<(), TryReserveError> {
    let segment = declaration.segment;
    if segment != 0 && !declaration.lineage_checked {
        push(
            findings,
            ProfileViolation::evidence(segment, EvidenceCheck::Lineage, None, None),
        )?;
    }

    let mut interval_count = 0_u64;
    let mut interval_excess = None;
    let mut has_valid_commit = false;
    let first_signature = graph
        .signatures
        .partition_point(|result| result.segment < segment);
    let signature_end = graph
        .signatures
        .partition_point(|result| result.segment <= segment);
    let mut signature_results = graph.signatures[first_signature..signature_end]
        .iter()
        .peekable();
    let first_frame = graph
        .frame_wire
        .partition_point(|frame| frame.segment < segment);
    let frame_end = graph
        .frame_wire
        .partition_point(|frame| frame.segment <= segment);
    for frame in &graph.frame_wire[first_frame..frame_end] {
        let ordinary = matches!(frame.class, FrameClass::Index | FrameClass::Counted);
        if ordinary {
            if frame.profile.valid_commit {
                report_interval(segment, interval_excess, interval_count, findings)?;
                interval_count = 0;
                interval_excess = None;
                has_valid_commit = true;
            } else {
                interval_count += 1;
                if interval_count == EVIDENCE_COMMIT_CADENCE + 1 {
                    interval_excess = Some(frame.position as u64);
                }
            }
        }

        let Some(signatures) =
            signature_results.next_if(|result| result.position == frame.position)
        else {
            if frame.frame_type == Some(FrameType::Commit as u64) && frame.profile.signatures_valid
            {
                push(
                    findings,
                    ProfileViolation::evidence(
                        segment,
                        EvidenceCheck::CommitUnsigned,
                        Some(frame.position as u64),
                        None,
                    ),
                )?;
            }
            continue;
        };
        let other_algorithms = signatures
            .checks
            .iter()
            .filter(|check| check.algorithm != EVIDENCE_ALGORITHM)
            .count() as u64;
        if ordinary && other_algorithms != 0 {
            push(
                findings,
                ProfileViolation::evidence(
                    segment,
                    EvidenceCheck::SignatureAlgorithm,
                    Some(frame.position as u64),
                    Some(other_algorithms),
                ),
            )?;
        }
        if frame.frame_type == Some(FrameType::Commit as u64) && frame.profile.signatures_valid {
            let mut pinned = signatures
                .checks
                .iter()
                .filter(|check| check.algorithm == EVIDENCE_ALGORITHM)
                .peekable();
            if pinned.peek().is_none() {
                push(
                    findings,
                    ProfileViolation::evidence(
                        segment,
                        EvidenceCheck::CommitUnsigned,
                        Some(frame.position as u64),
                        None,
                    ),
                )?;
            } else if !pinned.any(|check| check.authenticated) {
                push(
                    findings,
                    ProfileViolation::evidence(
                        segment,
                        EvidenceCheck::CommitUnauthenticated,
                        Some(frame.position as u64),
                        None,
                    ),
                )?;
            }
        }
    }
    report_interval(segment, interval_excess, interval_count, findings)?;

    if let Some(tail) = graph
        .segment_durability
        .binary_search_by_key(&segment, |result| result.segment)
        .ok()
        .map(|index| graph.segment_durability[index])
        .and_then(|result| result.uncommitted_tail)
    {
        push(
            findings,
            ProfileViolation::evidence(
                segment,
                EvidenceCheck::UncommittedTail,
                Some(tail.position as u64),
                Some(tail.count),
            ),
        )?;
    }
    if !has_valid_commit {
        push(
            findings,
            ProfileViolation::evidence(segment, EvidenceCheck::NoCommit, None, None),
        )?;
    }
    Ok(())
}

fn report_interval(
    segment: u64,
    position: Option<u64>,
    count: u64,
    findings: &mut Vec<ProfileViolation>,
) -> Result<(), TryReserveError> {
    if let Some(position) = position {
        push(
            findings,
            ProfileViolation::evidence(
                segment,
                EvidenceCheck::CommitInterval,
                Some(position),
                Some(count),
            ),
        )?;
    }
    Ok(())
}

/// The current interval's check is provisional until a valid commit or EOF.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Cadence {
    count: u64,
    first_excess: Option<u64>,
}

impl Cadence {
    pub(super) fn frame(
        &mut self,
        segment: u64,
        position: u64,
        valid_commit: bool,
    ) -> Option<ProfileViolation> {
        if valid_commit {
            return self.close(segment);
        }
        // A counted frame has a distinct positive position in this interval.
        self.count += 1;
        if self.count == COMMIT_CADENCE + 1 {
            self.first_excess = Some(position);
        }
        None
    }

    pub(super) fn finding(self, segment: u64) -> Option<ProfileViolation> {
        self.first_excess.map(|position| {
            ProfileViolation::stream(segment, StreamCheck::CommitInterval, position, self.count)
        })
    }

    pub(super) fn close(&mut self, segment: u64) -> Option<ProfileViolation> {
        std::mem::take(self).finding(segment)
    }
}

/// Only the last reaching item can accept parity.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct ParityCadence {
    reaching: Option<Reached>,
}

impl ParityCadence {
    /// Return a completed parity count. It becomes a finding only when a
    /// subsequent ordinary frame makes the preceding item's spans due.
    pub(super) fn advance(&mut self, position: u64, extent: Range<u64>) -> Option<(u64, u64)> {
        std::mem::replace(&mut self.reaching, Reached::new(position, extent))
            .and_then(Reached::missing)
    }

    pub(super) fn parity(&mut self, position: u64, span: Range<u64>) {
        if let Some(last) = &mut self.reaching {
            last.observe(position, span);
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Reached {
    position: u64,
    first: u64,
    count: u64,
    covered: u64,
}

impl Reached {
    fn new(position: u64, extent: Range<u64>) -> Option<Self> {
        let span = SPAN_BYTES as u64;
        let first = extent.start / span;
        let count = extent.end / span - first;
        (count != 0).then_some(Self {
            position,
            first,
            count,
            covered: 0,
        })
    }

    fn observe(&mut self, position: u64, span: Range<u64>) {
        let bytes = SPAN_BYTES as u64;
        let Some(slot) = position
            .checked_sub(self.position)
            .and_then(|distance| distance.checked_sub(1))
            .filter(|&slot| slot < self.count)
        else {
            return;
        };
        let start = (self.first + slot) * bytes;
        if span == (start..start + bytes) {
            self.covered += 1;
        }
    }

    fn missing(self) -> Option<(u64, u64)> {
        let count = self.count - self.covered;
        (count != 0).then_some((self.position, count))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v2::read::FrameProfileFacts;
    use crate::v2::{
        FrameSignatures, FrameWireResult, LinkState, PayloadOutcome, SignatureCheck,
        SignatureStatus,
    };

    fn declaration(profile: Profile) -> ProfileDeclaration {
        ProfileDeclaration {
            segment: 0,
            profile,
            lineage_checked: false,
            canonical_claimed: true,
        }
    }

    fn frame(position: usize, frame_type: u64) -> FrameWireResult {
        FrameWireResult {
            class: FrameClass::Counted,
            closing_index: false,
            detached: false,
            malformed: false,
            critical: Some(false),
            segment: 0,
            position,
            offset: position,
            length: 1,
            frame_type: Some(frame_type),
            decoded_length: Some(0),
            content_length: 1,
            payload_length: 1,
            signatures_length: 1,
            profile: FrameProfileFacts {
                stored_payload_length: Some(0),
                valid_commit: false,
                signatures_valid: true,
            },
            link: LinkState::Linked,
            payload: PayloadOutcome::Verified,
            stored: None,
            fold: crate::v2::forward::FrameFold::Folded,
        }
    }

    #[test]
    fn distribution_uses_wire_lengths_in_payload_content_signature_order() {
        let mut graph = RdfGraph::default();
        graph.profile_declarations.push(declaration(Profile::Dist));
        let mut oversized = frame(1, FrameType::Sealed as u64);
        oversized.decoded_length = Some(DIST_SIZE_CEILING + 1);
        oversized.payload_length = DIST_SIZE_CEILING + 7;
        oversized.profile.stored_payload_length = Some(DIST_SIZE_CEILING + 2);
        oversized.content_length = DIST_SIZE_CEILING + 3;
        oversized.signatures_length = DIST_SIZE_CEILING + 4;
        graph.frame_wire.push(oversized);
        let mut at_ceiling = frame(2, FrameType::Terms as u64);
        at_ceiling.decoded_length = Some(DIST_SIZE_CEILING);
        at_ceiling.payload_length = DIST_SIZE_CEILING + 5;
        at_ceiling.profile.stored_payload_length = Some(DIST_SIZE_CEILING);
        graph.frame_wire.push(at_ceiling);
        graph.frame_wire.push(FrameWireResult {
            position: 3,
            frame_type: None,
            ..oversized
        });

        evaluate_whole(&mut graph, 0).unwrap();

        assert_eq!(graph.profile_violations.len(), 3);
        assert_eq!(
            graph.profile_violations[0],
            ProfileViolation::distribution(
                0,
                DistributionCheck::DecodedSize,
                Some(1),
                Some(DIST_SIZE_CEILING + 1),
            )
        );
        assert_eq!(
            graph.profile_violations[1],
            ProfileViolation::distribution(
                0,
                DistributionCheck::StoredSize,
                Some(1),
                Some(DIST_SIZE_CEILING + 2),
            )
        );
        assert_eq!(
            graph.profile_violations[2],
            ProfileViolation::distribution(0, DistributionCheck::SealedFrame, Some(1), None,)
        );
    }

    #[test]
    fn malformed_commit_signatures_are_not_profile_signature_results() {
        let mut graph = RdfGraph::default();
        graph
            .profile_declarations
            .push(declaration(Profile::Evidence));
        let mut commit = frame(1, FrameType::Commit as u64);
        commit.profile.signatures_valid = false;
        graph.frame_wire.push(commit);

        evaluate_whole(&mut graph, 0).unwrap();

        assert_eq!(
            graph.profile_violations,
            [ProfileViolation::evidence(
                0,
                EvidenceCheck::NoCommit,
                None,
                None,
            )]
        );
    }

    #[test]
    fn valid_empty_commit_signatures_are_unsigned() {
        let mut graph = RdfGraph::default();
        graph
            .profile_declarations
            .push(declaration(Profile::Evidence));
        let mut commit = frame(1, FrameType::Commit as u64);
        commit.profile.valid_commit = true;
        graph.frame_wire.push(commit);

        evaluate_whole(&mut graph, 0).unwrap();

        assert_eq!(
            graph.profile_violations,
            [ProfileViolation::evidence(
                0,
                EvidenceCheck::CommitUnsigned,
                Some(1),
                None,
            )]
        );
    }

    #[test]
    fn evidence_interval_reports_the_1025th_frame_and_final_count() {
        let mut graph = RdfGraph::default();
        graph
            .profile_declarations
            .push(declaration(Profile::Evidence));
        graph
            .frame_wire
            .extend((1..=1_030).map(|position| frame(position, FrameType::Blob as u64)));

        evaluate_whole(&mut graph, 0).unwrap();

        assert!(
            graph
                .profile_violations
                .contains(&ProfileViolation::evidence(
                    0,
                    EvidenceCheck::CommitInterval,
                    Some(1_025),
                    Some(1_030),
                ))
        );
    }

    #[test]
    fn authenticated_pinned_commit_passes_evidence_signature_checks() {
        let mut graph = RdfGraph::default();
        graph
            .profile_declarations
            .push(declaration(Profile::Evidence));
        let mut commit = frame(1, FrameType::Commit as u64);
        commit.profile.valid_commit = true;
        graph.frame_wire.push(commit);
        graph.signatures.push(FrameSignatures {
            segment: 0,
            position: 1,
            offset: 1,
            checks: vec![SignatureCheck {
                algorithm: EVIDENCE_ALGORITHM,
                key_id: [0; 32],
                status: SignatureStatus::Valid,
                coverage_first: 0,
                coverage_end: 1,
                authenticated: true,
            }],
        });

        evaluate_whole(&mut graph, 0).unwrap();

        assert_eq!(graph.profile_violations, []);
    }
}
