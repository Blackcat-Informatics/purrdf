// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use crate::v2::frame::FrameWire;
use crate::v2::parity::{ParityPayload, forward::UnprotectedTail};
use crate::v2::{
    CommitCheck, ContentError, FileEnd, FrameEnvelope, FrameType, LinkState, ParityFindingKind,
    PayloadDamage, PayloadRefusal, PayloadState, ReadFailure, RowFindings, SegmentAuthentication,
    SignatureCheck, StoredState, UnknownFrameType, Visibility, WireError,
};

use super::index::PrefixClaim;
use super::session::{Point, Resynchronization, Tail};
use super::storage::Finding as StorageFinding;

/// Whether a frame contributes decoded content.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FrameFold {
    /// The frame folds.
    Folded,
    /// The frame supplies durability or index metadata.
    NotContent,
    /// The frame is excluded for the given reason.
    Opaque(OpaqueReason),
}

/// Fold, verification, and findings of one observed frame.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct FrameFoldResult {
    pub(in crate::v2) class: crate::v2::link::FrameClass,
    /// Whether the frame type names a closing index under its segment's registry.
    pub(in crate::v2) closing_index: bool,
    pub(super) authenticated: u64,
    pub(super) skipped_rebuilds: Vec<Option<u64>>,
    pub(super) selection: Option<super::selection::FrameSelection>,
    /// Segment ordinal, counted from the first segment the stream reads; see
    /// [`Stream::starting_at`](crate::v2::forward::Stream::starting_at).
    pub segment: u64,
    /// Item position within the segment.
    pub position: u64,
    /// File-relative byte offset of the original frame.
    pub offset: u64,
    /// Length of the original encoded frame in bytes.
    pub length: u64,
    /// Frame type code as read, including unknown codes.
    pub frame_type: Option<u64>,
    /// Frame fold state.
    pub state: FrameFold,
    /// Independent verification or admission results.
    pub checks: FrameChecks,
    /// Findings associated with this frame.
    pub findings: FrameFindings,
    /// Checked signatures in wire order.
    pub signatures: Vec<SignatureCheck>,
}

/// Wire, content, index and parity findings for a frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct FrameFindings {
    /// Failure to authenticate or admit a private opening.
    pub sealing: Option<super::SealFinding>,
    pub(in crate::v2) sealing_wire: Option<(Option<WireError>, WireError)>,
    pub(in crate::v2) inner_payload: bool,
    pub(super) rebuild_not_run: bool,
    pub(in crate::v2) admission: AdmissionFindings,
    /// One payload digest finding for each damaged unit in this frame.
    pub unit_mismatches: u64,
    /// First wire grammar violation, when reported.
    pub wire: Option<WireError>,
    /// Content grammar or capacity finding, when reported.
    pub content: Option<ContentFinding>,
    /// Mismatches of checked prefix claims in claim order.
    pub index_mismatches: [Option<PrefixClaim>; 3],
    /// The comparison outcomes of a summary's value range and membership
    /// entries with the rows they cover, when the summary was compared.
    pub summary_claims: [Option<crate::v2::SummaryClaim>; 2],
    /// The comparison outcome of a `string_index` or `source_index` claim with
    /// the sources it names, when the frame was compared.
    pub index_claim: Option<crate::v2::SummaryClaim>,
    // A table can be damaged, report both shard mismatches, and report
    // stale or unexplained placement evidence.
    /// Parity findings in check order.
    pub parity: [Option<ParityFindingKind>; 4],
}

/// The bounded, frame-local findings from the dictionary and row admission.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::v2) struct AdmissionFindings {
    pub(in crate::v2) order_violated: bool,
    pub(in crate::v2) rows: RowFindings,
    pub(in crate::v2) missing_values: usize,
    pub(in crate::v2) ill_formed_term: bool,
}

impl FrameFindings {
    pub(super) fn mark_sealing_wire(&mut self, cause: WireError) {
        let outer = self.sealing_wire.map_or(self.wire, |(outer, _)| outer);
        self.sealing_wire = Some((outer, cause));
        self.wire = Some(cause);
    }

    pub(super) fn retain_content(&mut self, checks: &mut super::ContentChecks) -> Vec<Option<u64>> {
        let skipped = std::mem::take(&mut checks.skipped_rebuilds);
        self.rebuild_not_run = !skipped.is_empty();
        self.unit_mismatches = checks.unit_mismatches;
        self.admission.rows = checks.rows;
        self.admission.order_violated = checks.order_violated;
        if let Some(terms) = &checks.terms {
            self.admission.order_violated |= terms.declared_order_violated;
            self.admission.rows.forward_reference |= terms.forward_reference;
            self.admission.rows.position_constraint |= terms.position_constraint;
            self.admission.missing_values = terms.missing_values.len();
            self.admission.ill_formed_term = terms.ill_formed_term;
        }
        skipped
    }
}

/// Independent verification results of a frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct FrameChecks {
    /// Frame link verification result.
    pub link: LinkState,
    /// Compressed stored-byte verdict, when applicable.
    pub stored: Option<StoredState>,
    /// Independent decoded payload verdict.
    pub payload: PayloadVerdict,
    /// Commit count and root verification, when applicable.
    pub commit: Option<CommitCheck>,
    /// Unrecognized type and its criticality, when present.
    pub unknown_type: Option<UnknownFrameType>,
}

/// Result of the decoded payload check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PayloadVerdict {
    /// The ciphertext authentication or full commitment failed.
    SealFailed,
    /// Decoded length and digest verified.
    Verified,
    /// The reader could not perform the check.
    Unchecked(PayloadRefusal),
    /// A payload field violates wire grammar.
    Malformed,
    /// The codec rejected the compressed input.
    DecodeFailed,
    /// Bytes remained after the compressed frame.
    TrailingCompressedBytes,
    /// The decoded length differs from its declaration.
    DecodedLength,
    /// The decoded digest differs from its declaration.
    PayloadDigest,
    /// A `stored_reference` names no eligible, verified direct frame earlier
    /// in its segment.
    ReferenceTarget,
}

impl PayloadVerdict {
    pub(in crate::v2) const fn outcome(self) -> crate::v2::PayloadOutcome {
        use crate::v2::{PayloadOutcome, PayloadUnchecked};
        match self {
            Self::Verified => PayloadOutcome::Verified,
            Self::Unchecked(refusal) if refusal.is_unknown_codec() => {
                PayloadOutcome::Unchecked(PayloadUnchecked::UnknownCodec)
            }
            Self::Unchecked(_) => PayloadOutcome::Unchecked(PayloadUnchecked::ExceedsCapacity),
            _ => PayloadOutcome::Damaged,
        }
    }

    pub(in crate::v2) const fn damaged(damage: &PayloadDamage) -> Self {
        match damage {
            PayloadDamage::Malformed => Self::Malformed,
            PayloadDamage::DecodeFailed(_) => Self::DecodeFailed,
            PayloadDamage::TrailingCompressedBytes => Self::TrailingCompressedBytes,
            PayloadDamage::DecodedLength => Self::DecodedLength,
            PayloadDamage::PayloadDigest => Self::PayloadDigest,
            PayloadDamage::ReferenceTarget => Self::ReferenceTarget,
        }
    }

    pub(in crate::v2) const fn read(payload: &PayloadState<'_>) -> Self {
        match payload {
            PayloadState::Verified(_) => Self::Verified,
            PayloadState::Unchecked(reason) => Self::Unchecked(*reason),
            PayloadState::Damaged(damage) => Self::damaged(damage),
        }
    }
}

/// Failure found while interpreting decoded content.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ContentFinding {
    /// A content field violates its grammar.
    Malformed(WireError),
    /// A newer enumeration value occurs in the content.
    Unknown {
        /// Enclosing frame type and its critical flag (P2-62).
        kind: UnknownFrameType,
        /// File-relative or record-relative byte offset, according to the finding.
        offset: usize,
    },
    /// The read refused the given formed-byte total.
    FormedCapacity(u64),
}

impl ContentFinding {
    pub(super) fn read(error: ReadFailure, frame: FrameType) -> Result<Self, ReadFailure> {
        Ok(match error {
            ReadFailure::Wire(cause) | ReadFailure::Content(ContentError::Malformed(cause)) => {
                Self::Malformed(cause)
            }
            ReadFailure::Content(ContentError::UnknownEnumeration { offset, .. }) => {
                let code = frame as u64;
                let kind = if frame.critical() {
                    UnknownFrameType::Critical(code)
                } else {
                    UnknownFrameType::Noncritical(code)
                };
                Self::Unknown { kind, offset }
            }
            ReadFailure::Content(ContentError::FormedCapacity(total)) => {
                Self::FormedCapacity(total)
            }
            other => return Err(other),
        })
    }

    pub(in crate::v2) const fn reason(self) -> OpaqueReason {
        match self {
            Self::Malformed(_) => OpaqueReason::Malformed,
            Self::Unknown {
                kind: UnknownFrameType::Critical(_),
                ..
            } => OpaqueReason::UnsupportedCritical,
            Self::Unknown { .. } => OpaqueReason::UnknownFrameType,
            Self::FormedCapacity(_) => OpaqueReason::ExceedsCapacity,
        }
    }
}

impl FrameFoldResult {
    /// Declarations that forward access did not rebuild, in charge order.
    /// Standalone declarations have no member index.
    pub fn skipped_rebuilds(&self) -> &[Option<u64>] {
        &self.skipped_rebuilds
    }

    /// Write the P7 list of rebuild results for this forward frame.
    ///
    /// # Errors
    /// Returns the sink error if the records cannot be written.
    pub fn write_rebuild_results<W: std::io::Write + ?Sized>(
        &self,
        sink: &mut W,
    ) -> std::io::Result<()> {
        use purrdf_lex::cbor::head::write_head;

        write_head(sink, 4, self.skipped_rebuilds.len() as u64)?;
        for &member in self.skipped_rebuilds() {
            sink.write_all(&[0x82])?;
            crate::v2::fields::write_option(sink, member, |sink, index| {
                write_head(sink, 0, index)
            })?;
            sink.write_all(&[0x81, 4])?;
        }
        Ok(())
    }

    /// Retain a frame for a caller-owned report after its callback ends.
    ///
    /// # Errors
    /// Returns an allocation refusal when the report data cannot be retained.
    pub fn try_clone(&self) -> Result<Self, std::collections::TryReserveError> {
        let mut signatures = Vec::new();
        signatures.try_reserve_exact(self.signatures.len())?;
        signatures.extend_from_slice(&self.signatures);
        let mut skipped_rebuilds = Vec::new();
        skipped_rebuilds.try_reserve_exact(self.skipped_rebuilds.len())?;
        skipped_rebuilds.extend_from_slice(&self.skipped_rebuilds);
        Ok(Self {
            class: self.class,
            closing_index: self.closing_index,
            authenticated: self.authenticated,
            segment: self.segment,
            position: self.position,
            offset: self.offset,
            length: self.length,
            frame_type: self.frame_type,
            state: self.state,
            checks: self.checks,
            findings: self.findings,
            signatures,
            skipped_rebuilds,
            // Selection consumes the original settlement, never a report copy.
            selection: None,
        })
    }
    pub(in crate::v2) const fn key(&self) -> (u64, u64) {
        (self.segment, self.position)
    }
}

/// Update to a temporary frame result at an input point.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FrameFoldChange<'a> {
    /// Insert or replace a frame result for the duration of the callback.
    Set(&'a FrameFoldResult),
    /// Withdraw a temporary frame record from the result view.
    Remove {
        /// Segment ordinal, counted from the first segment the stream reads; see
        /// [`Stream::starting_at`](crate::v2::forward::Stream::starting_at).
        segment: u64,
        /// Item position within the segment.
        position: u64,
    },
}

/// The counted ordinary frames of a segment beyond its latest valid commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct UncommittedFrameTail {
    /// Item position of the first counted frame after the commit, or opener.
    pub position: u64,
    /// Counted frames in the tail. Index and transparent frames do not count.
    pub count: u64,
}

/// Durability, authentication, and parity-tail evidence for a readable segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SegmentProgress {
    pub(in crate::v2) frame_records: u64,
    /// Ordinary frames before the first broken ordinary link.
    pub anchored_frames: u64,
    /// Ordinary frames through the last valid commit.
    pub committed_frames: u64,
    /// The segment ordinal and its signature-based coverage.
    pub authentication: SegmentAuthentication,
    /// Bytes beyond the last protected span.
    pub unprotected_tail: Option<UnprotectedTail>,
}

impl SegmentProgress {
    pub(super) const fn segment(self) -> u64 {
        self.authentication.segment
    }
}

/// Change to a readable segment's temporary progress at an observed point.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SegmentProgressChange {
    /// Insert or replace progress for a segment ordinal.
    Set(SegmentProgress),
    /// Withdraw temporary progress. Settled progress for that segment stays available.
    Remove(u64),
}

/// One complete item outside the opener, frame and closing-hint grammars.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ItemFinding {
    /// File-relative segment ordinal.
    pub segment: u64,
    /// Item position within that segment.
    pub position: u64,
    /// Byte offset of the original item.
    pub offset: u64,
    /// Length of the original item.
    pub length: u64,
    /// Why the item was not understood.
    pub classification: Result<u64, crate::v2::MalformedReason>,
}

impl ItemFinding {
    const fn key(self) -> (u64, u64) {
        (self.segment, self.position)
    }
}

/// A replacement to an item finding seen only in a projected result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ItemFindingChange {
    /// Insert or replace the finding for this item.
    Set(ItemFinding),
    /// Withdraw the projected finding for the given segment and position.
    Remove {
        /// File-relative segment ordinal.
        segment: u64,
        /// Item position within the segment.
        position: u64,
    },
}

/// A refused decoded-byte charge for a resync candidate within a segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SegmentRecoveryRefusal {
    /// File-relative ordinal of the preceding segment.
    pub segment: u64,
    /// Position of the item or region that contains the candidate.
    pub position: u64,
    /// Byte offset of the candidate.
    pub offset: u64,
    /// Requested aggregate decoded-byte charge.
    pub count: u64,
}

impl thin_rust_error::StructuredError for SegmentRecoveryRefusal {
    thin_rust_error::error_visit! {
        @record self{segment,position,offset,count}=>"gts-forward-segment-recovery-refusal"{
            "segment"=>Unsigned(u128::from(self.segment)),"position"=>Unsigned(u128::from(self.position)),
            "offset"=>ByteCount(u128::from(self.offset)),"count"=>ByteCount(u128::from(self.count)),
        }
    }
}

/// Previous result view owned by one consumer of a stream.
#[derive(Debug, Default)]
pub struct ResultCursor {
    previous: Option<Observation>,
    folds: Vec<FrameFoldResult>,
    projected_storage: Vec<StorageFinding>,
    openers: Vec<super::SegmentOpener>,
    segments: Vec<SegmentProgress>,
    items: Vec<ItemFinding>,
    recovery_refusal: Option<SegmentRecoveryRefusal>,
    sealing: Vec<super::SealNotice>,
    profile: Vec<crate::v2::ProfileViolation>,
    tails: Vec<(u64, UncommittedFrameTail)>,
}

pub(super) struct CursorProjection {
    pub(super) folds: Vec<FrameFoldResult>,
    pub(super) storage: Vec<StorageFinding>,
    pub(super) openers: Vec<super::SegmentOpener>,
    pub(super) segments: Vec<SegmentProgress>,
    pub(super) items: Vec<ItemFinding>,
    pub(super) recovery_refusal: Option<SegmentRecoveryRefusal>,
    pub(super) sealing: Vec<super::SealNotice>,
    pub(super) profile: Vec<crate::v2::ProfileViolation>,
    pub(super) tails: Vec<(u64, UncommittedFrameTail)>,
}

impl ResultCursor {
    pub(super) const fn observed_point(&self) -> Option<Point> {
        match self.previous {
            Some(observation) => Some(observation.point),
            None => None,
        }
    }

    pub(super) fn projected_frames(&self) -> &[FrameFoldResult] {
        &self.folds
    }

    fn prepare_tails(
        &self,
        tails: &[(u64, UncommittedFrameTail)],
        changes: &mut PointChanges,
    ) -> Result<(), ReadFailure> {
        debug_assert!(tails.windows(2).all(|pair| pair[0].0 < pair[1].0));
        let mut previous = self.tails.iter().peekable();
        for &(segment, tail) in tails {
            while let Some(&(old, _)) = previous.next_if(|(old, _)| *old < segment) {
                changes.uncommitted_tail(old, None)?;
            }
            if previous.next_if(|(old, _)| *old == segment) != Some(&(segment, tail)) {
                changes.uncommitted_tail(segment, Some(tail))?;
            }
        }
        for &(segment, _) in previous {
            changes.uncommitted_tail(segment, None)?;
        }
        Ok(())
    }

    fn prepare_profile(
        &self,
        mut profile: Vec<crate::v2::ProfileViolation>,
        changes: &mut PointChanges,
    ) -> Result<Vec<crate::v2::ProfileViolation>, ReadFailure> {
        profile.sort_unstable_by_key(|finding| finding.key());
        let mut previous = self.profile.iter().peekable();
        for &finding in &profile {
            while let Some(old) = previous.next_if(|old| old.key() < finding.key()) {
                changes.profile(*old, false)?;
            }
            if previous.next_if(|old| old.key() == finding.key()) != Some(&finding) {
                changes.profile(finding, true)?;
            }
        }
        for old in previous {
            changes.profile(*old, false)?;
        }
        Ok(profile)
    }

    fn prepare_segments(
        &self,
        segments: &[SegmentProgress],
        changes: &mut PointChanges,
    ) -> Result<(), ReadFailure> {
        debug_assert!(
            segments
                .windows(2)
                .all(|pair| pair[0].segment() < pair[1].segment())
        );
        let mut previous = self.segments.iter().peekable();
        let mut push = |change| crate::v2::fields::push(&mut changes.segments, change);
        for &progress in segments {
            let segment = progress.segment();
            while let Some(old) = previous.next_if(|old| old.segment() < segment) {
                push(SegmentProgressChange::Remove(old.segment()))?;
            }
            if previous.next_if(|old| old.segment() == segment) != Some(&progress) {
                push(SegmentProgressChange::Set(progress))?;
            }
        }
        for old in previous {
            push(SegmentProgressChange::Remove(old.segment()))?;
        }
        Ok(())
    }

    fn prepare_items(
        &self,
        items: &[ItemFinding],
        changes: &mut PointChanges,
    ) -> Result<(), ReadFailure> {
        let mut previous = self.items.iter().peekable();
        let mut push = |change| crate::v2::fields::push(&mut changes.items, change);
        for &item in items {
            while let Some(old) = previous.next_if(|old| old.key() < item.key()) {
                push(ItemFindingChange::Remove {
                    segment: old.segment,
                    position: old.position,
                })?;
            }
            if previous.next_if(|old| old.key() == item.key()) != Some(&item) {
                push(ItemFindingChange::Set(item))?;
            }
        }
        for old in previous {
            push(ItemFindingChange::Remove {
                segment: old.segment,
                position: old.position,
            })?;
        }
        Ok(())
    }

    pub(super) fn advance(
        &mut self,
        observation: &Observation,
        projection: CursorProjection,
        mut deliver: impl FnMut(FrameFoldChange<'_>),
    ) -> Result<PointChanges, ReadFailure> {
        let CursorProjection {
            folds,
            mut storage,
            openers,
            segments,
            items,
            recovery_refusal,
            mut sealing,
            profile,
            tails,
        } = projection;
        storage.sort_unstable_by_key(|finding| finding.offset);
        let mut changes = observation.changes(self.previous.as_ref());
        self.prepare_tails(&tails, &mut changes)?;
        self.prepare_segments(&segments, &mut changes)?;
        self.prepare_items(&items, &mut changes)?;
        if self.recovery_refusal != recovery_refusal {
            crate::v2::fields::push(
                &mut changes.projections,
                PointChange::SegmentRecoveryRefusal(recovery_refusal),
            )?;
        }
        let mut previous = self.projected_storage.iter().peekable();
        for finding in &storage {
            while let Some(old) = previous.next_if(|old| old.offset < finding.offset) {
                changes.project_storage(old.offset, None)?;
            }
            if previous.next_if(|old| old.offset == finding.offset) != Some(finding) {
                changes.project_storage(finding.offset, Some(*finding))?;
            }
        }
        for old in previous {
            changes.project_storage(old.offset, None)?;
        }
        sealing.sort_unstable_by_key(|notice| (notice.key(), notice.count()));
        // A projection can settle multiple envelopes under the same unresolved key.
        sealing.dedup_by(|newer, older| {
            if newer.key() != older.key() {
                return false;
            }
            *older = *newer;
            true
        });
        let mut previous = self.sealing.iter().peekable();
        for &notice in &sealing {
            while let Some(old) = previous.next_if(|old| old.key() < notice.key()) {
                changes.seal_notice(*old, false)?;
            }
            if previous.next_if(|old| old.key() == notice.key()) != Some(&notice) {
                changes.seal_notice(notice, true)?;
            }
        }
        for old in previous {
            changes.seal_notice(*old, false)?;
        }
        let mut previous = self.openers.iter().peekable();
        for opener in &openers {
            while let Some(old) = previous.next_if(|old| old.segment < opener.segment) {
                crate::v2::fields::push(&mut changes.openers, OpenerChange::Remove(old.segment))?;
            }
            if previous.next_if(|old| old.segment == opener.segment) != Some(opener) {
                crate::v2::fields::push(&mut changes.openers, OpenerChange::Set(*opener))?;
            }
        }
        for old in previous {
            crate::v2::fields::push(&mut changes.openers, OpenerChange::Remove(old.segment))?;
        }
        let profile = self.prepare_profile(profile, &mut changes)?;
        let mut previous = self.folds.iter().peekable();
        for frame in &folds {
            while let Some(old) = previous.next_if(|old| old.key() < frame.key()) {
                deliver(FrameFoldChange::Remove {
                    segment: old.segment,
                    position: old.position,
                });
            }
            if previous.next_if(|old| old.key() == frame.key()) != Some(frame) {
                deliver(FrameFoldChange::Set(frame));
            }
        }
        for old in previous {
            deliver(FrameFoldChange::Remove {
                segment: old.segment,
                position: old.position,
            });
        }
        self.folds = folds;
        self.projected_storage = storage;
        self.openers = openers;
        self.segments = segments;
        self.items = items;
        self.recovery_refusal = recovery_refusal;
        self.sealing = sealing;
        self.profile = profile;
        self.tails = tails;
        self.previous = Some(*observation);
        Ok(changes)
    }
}

/// First applicable reason a frame cannot fold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum OpaqueReason {
    /// No segment key could be obtained for this private frame.
    MissingKey,
    /// The wire or content grammar does not hold.
    Malformed,
    /// The frame link is broken.
    ChainBreak,
    /// An earlier unsupported critical frame stopped the fold.
    Stopped,
    /// The decoded payload does not verify.
    Damaged,
    /// A critical frame or content value is unsupported.
    UnsupportedCritical,
    /// The storage form or codec is unsupported.
    UnknownCodec,
    /// A configured capacity refused the frame.
    ExceedsCapacity,
    /// A noncritical type or content value is unknown.
    UnknownFrameType,
}

impl FrameFold {
    pub(super) const fn left_out(self) -> u64 {
        match self {
            Self::Opaque(_) => 1,
            Self::Folded | Self::NotContent => 0,
        }
    }

    pub(super) fn checked(
        wire: &FrameWire<'_>,
        malformed: bool,
        payload: ParityPayload,
        stopped: bool,
        envelope: &FrameEnvelope<'_>,
        parity_unknown: bool,
    ) -> Self {
        Self::wire_checks(
            wire.kind,
            wire.unknown(matches!(payload, ParityPayload::Verified)),
            (!envelope.transparent()).then_some(wire.link.state),
            malformed,
            payload,
            stopped,
            parity_unknown,
        )
    }

    pub(in crate::v2) const fn wire_checks(
        kind: Option<FrameType>,
        unknown_type: Option<UnknownFrameType>,
        ordinary_link: Option<LinkState>,
        malformed: bool,
        payload: ParityPayload,
        stopped: bool,
        parity_unknown: bool,
    ) -> Self {
        use OpaqueReason as Reason;
        if matches!(kind, Some(FrameType::Parity)) && !parity_unknown {
            return Self::NotContent;
        }
        if malformed {
            return Self::Opaque(Reason::Malformed);
        }
        if matches!(ordinary_link, Some(LinkState::Broken)) {
            return Self::Opaque(Reason::ChainBreak);
        }
        if stopped {
            return Self::Opaque(Reason::Stopped);
        }
        if matches!(payload, ParityPayload::Damaged) {
            return Self::Opaque(Reason::Damaged);
        }
        if matches!(unknown_type, Some(UnknownFrameType::Critical(_))) {
            return Self::Opaque(Reason::UnsupportedCritical);
        }
        if let ParityPayload::Unchecked(refusal) = payload {
            return Self::Opaque(if refusal.is_unknown_codec() {
                Reason::UnknownCodec
            } else {
                Reason::ExceedsCapacity
            });
        }
        if unknown_type.is_some() || parity_unknown {
            return Self::Opaque(Reason::UnknownFrameType);
        }
        if matches!(
            kind,
            Some(
                FrameType::Commit
                    | FrameType::Index
                    | FrameType::StructuralIndex
                    | FrameType::Snapshot
                    | FrameType::Certification
                    | FrameType::Summary
                    | FrameType::StatePage
                    | FrameType::Executable
                    | FrameType::StringIndex
                    | FrameType::SourceIndex
            )
        ) {
            Self::NotContent
        } else {
            Self::Folded
        }
    }
}

/// Recovery evidence present only in this observed end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RecoveryFinding {
    /// A scanned opener ends the failed region.
    Recovered {
        /// File-relative offset of the recovered opener.
        opener: u64,
        /// Framing damage before the accepted opener, when present.
        damage: Option<Tail>,
        /// Recovery evidence for a resynchronization opener.
        resync: Resynchronization,
    },
    /// The decoded budget refused a recovery candidate.
    Capacity {
        /// File-relative or record-relative byte offset, according to the finding.
        offset: u64,
        /// Requested count when a capacity was exceeded.
        count: u64,
    },
}

/// Summary changes at one input point, in reporting order.
#[derive(Debug)]
pub struct PointChanges {
    summary: [Option<PointChange>; 14],
    projections: Vec<PointChange>,
    openers: Vec<OpenerChange>,
    segments: Vec<SegmentProgressChange>,
    items: Vec<ItemFindingChange>,
}

/// Change to a temporary segment opener at an observed input point.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenerChange {
    /// Insert or replace the opener for its segment ordinal.
    Set(super::SegmentOpener),
    /// Withdraw the temporary opener for this ordinal.
    Remove(u64),
}

impl PointChanges {
    /// Changes to the temporary opener records, in segment order.
    pub fn openers(&self) -> impl Iterator<Item = OpenerChange> + '_ {
        self.openers.iter().copied()
    }
    /// Temporary progress changes for readable segments, in segment order.
    ///
    /// A segment with an unreadable opener has zero coverage and no progress record.
    /// Keep live closure events separately from these temporary replacements.
    pub fn segments(&self) -> impl Iterator<Item = SegmentProgressChange> + '_ {
        self.segments.iter().copied()
    }

    /// Temporary item finding changes, in segment and position order.
    pub fn items(&self) -> impl Iterator<Item = ItemFindingChange> + '_ {
        self.items.iter().copied()
    }

    /// Iterate over the fields that changed.
    pub fn iter(&self) -> impl Iterator<Item = PointChange> + '_ {
        self.summary
            .iter()
            .flatten()
            .chain(&self.projections)
            .copied()
    }

    fn seal_notice(&mut self, notice: super::SealNotice, present: bool) -> Result<(), ReadFailure> {
        Ok(crate::v2::fields::push(
            &mut self.projections,
            PointChange::Sealing { notice, present },
        )?)
    }

    fn profile(
        &mut self,
        finding: crate::v2::ProfileViolation,
        present: bool,
    ) -> Result<(), ReadFailure> {
        Ok(crate::v2::fields::push(
            &mut self.projections,
            PointChange::Profile { finding, present },
        )?)
    }

    fn project_storage(
        &mut self,
        offset: u64,
        finding: Option<StorageFinding>,
    ) -> Result<(), ReadFailure> {
        crate::v2::fields::push(
            &mut self.projections,
            PointChange::ProjectedStorage { offset, finding },
        )?;
        Ok(())
    }

    fn uncommitted_tail(
        &mut self,
        segment: u64,
        tail: Option<UncommittedFrameTail>,
    ) -> Result<(), ReadFailure> {
        Ok(crate::v2::fields::push(
            &mut self.projections,
            PointChange::UncommittedTail { segment, tail },
        )?)
    }
}

/// Replacement for one field of the incremental read summary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PointChange {
    /// Replace or withdraw a temporary profile finding. A withdrawal does
    /// not erase a settled event for the same segment, position and check.
    Profile {
        /// The affected segment, item and check, with its observed count.
        finding: crate::v2::ProfileViolation,
        /// True to set the projection and false to withdraw it.
        present: bool,
    },
    /// Replace or withdraw temporary sealing evidence. Withdrawal reveals the settled event, if any.
    Sealing {
        /// The affected segment and earlier item or indexes.
        notice: super::SealNotice,
        /// True for a projection to apply and false when that projection no longer applies.
        present: bool,
    },
    /// Whether the caller is observing a declared end.
    End(bool),
    /// How the file prefix ends.
    FileEnd(FileEnd),
    /// Number of omitted frames, items, retained damaged regions and torn tails.
    LeftOut(u64),
    /// Visibility and suppression authentication.
    Visibility(Visibility),
    /// Current input byte position.
    Position(u64),
    /// Exclusive byte end of the last segment in the result, if it has one.
    ///
    /// This excludes a torn or unread remainder, even when the input
    /// position has advanced into it.
    SegmentEnd(Option<u64>),
    /// Number of segment openers in this result, including temporary recovery.
    SegmentCount(u64),
    /// An already observed undelimitable remainder before a source failed.
    DamageBeforeFailure(Option<Tail>),
    /// Ordinary frames through and including the current segment’s latest valid commit.
    CommittedFrames(u64),
    /// Current incomplete or unreadable tail.
    Tail(Option<Tail>),
    /// Current segment’s bytes beyond used parity.
    UnprotectedTail(Option<UnprotectedTail>),
    /// Set or withdraw the projected uncommitted tail for a segment.
    ///
    /// Withdrawing a projection does not discard the tail published when
    /// that segment closed in the live stream.
    UncommittedTail {
        /// File-relative segment ordinal.
        segment: u64,
        /// New tail and its finding position, if present at this point.
        tail: Option<UncommittedFrameTail>,
    },
    /// Authentication summary of the current segment.
    Authentication(Option<SegmentAuthentication>),
    /// Recovery observed in this point but not settled in the live stream.
    EndRecovery(Option<RecoveryFinding>),
    /// Replace or withdraw the temporary candidate charge in the preceding segment.
    SegmentRecoveryRefusal(Option<SegmentRecoveryRefusal>),
    /// Provisional offsets and locator findings at the observed segment's end.
    /// The slots are cleared when the claims settle or become misplaced.
    Storage([Option<StorageFinding>; 2]),
    /// A finding made when a temporary projection settles a closing hint.
    /// It is withdrawn when the projection changes or the live stream settles it.
    ProjectedStorage {
        /// File-relative byte offset of the closing hint.
        offset: u64,
        /// Finding to insert, or no finding to withdraw an earlier one.
        finding: Option<StorageFinding>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Observation {
    pub(super) point: Point,
    pub(super) recovery: Option<RecoveryFinding>,
    pub(super) storage: [Option<StorageFinding>; 2],
}

impl Observation {
    pub(super) fn changes(&self, previous: Option<&Self>) -> PointChanges {
        let point = self.point;
        let before = previous.map(|previous| previous.point);
        PointChanges {
            summary: [
                change(before.map(|p| p.end), point.end, PointChange::End),
                change(
                    before.map(|p| p.file_end),
                    point.file_end,
                    PointChange::FileEnd,
                ),
                change(
                    before.map(|p| p.position),
                    point.position,
                    PointChange::Position,
                ),
                change(
                    before.map(|p| p.segment_end),
                    point.segment_end,
                    PointChange::SegmentEnd,
                ),
                change(
                    before.map(|p| p.segment_count),
                    point.segment_count,
                    PointChange::SegmentCount,
                ),
                change(
                    Some(before.and_then(|p| p.damage_before_failure)),
                    point.damage_before_failure,
                    PointChange::DamageBeforeFailure,
                ),
                change(
                    before.map(|p| p.committed_frames),
                    point.committed_frames,
                    PointChange::CommittedFrames,
                ),
                change(
                    before.map(|p| p.left_out),
                    point.left_out,
                    PointChange::LeftOut,
                ),
                change(
                    before.map(|p| p.visibility),
                    point.visibility,
                    PointChange::Visibility,
                ),
                change(before.map(|p| p.tail), point.tail, PointChange::Tail),
                change(
                    before.map(|p| p.unprotected_tail),
                    point.unprotected_tail,
                    PointChange::UnprotectedTail,
                ),
                change(
                    before.map(|p| p.authentication),
                    point.authentication,
                    PointChange::Authentication,
                ),
                change(
                    previous.map(|p| p.recovery),
                    self.recovery,
                    PointChange::EndRecovery,
                ),
                change(
                    Some(previous.map_or([None; 2], |p| p.storage)),
                    self.storage,
                    PointChange::Storage,
                ),
            ],
            projections: Vec::new(),
            openers: Vec::new(),
            segments: Vec::new(),
            items: Vec::new(),
        }
    }
}

fn change<T: Copy + PartialEq>(
    previous: Option<T>,
    current: T,
    replace: impl FnOnce(T) -> PointChange,
) -> Option<PointChange> {
    (previous.as_ref() != Some(&current)).then(|| replace(current))
}
