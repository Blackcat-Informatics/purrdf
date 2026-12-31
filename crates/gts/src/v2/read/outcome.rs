// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The public findings and failures of a whole-file read: skipped segments,
//! file ends, signature, durability, recovery and index outcomes, and the
//! read error with its reasons.

use core::fmt;
use core::num::NonZeroU64;
use std::borrow::Cow;

use purrdf_lex::cbor::StructuralError;

use super::RecoveryDepth;
use super::file_findings::SourceReadFailure;
use super::work::ReadStop;
use crate::v2::canonical::ReadLabellingError;
use crate::v2::forward::OpenerState;
use crate::v2::references::ReferenceFindings;
use crate::v2::{
    ContentError, DIGEST_LENGTH, DefinitionFindings, FoldError, FrameType, Generation,
    IndexPrefixCheck, ItemKind, MalformedReason, ParitySolveError, PayloadDamage, PayloadRefusal,
    RowFindings, SegmentCheckError, SignatureCheck, UnknownFrameType, ValueName, WireError,
};

impl super::RdfGraph<'_> {
    // P4 §6.2 permits folded declarations without verified bodies. Strict
    // consumers count those failures as omissions in require_outer_content.
    pub(super) fn require_materialized(self) -> Result<Self, ReadError> {
        if let Some((failure, _)) = self.failed_source {
            return Err(ReadError {
                offset: failure.offset as usize,
                failure: ReadFailure::SourceRead(failure),
            });
        }
        if let Some(refused) = self.item_refusal {
            return Err(refused.into());
        }
        if let Some(offset) = self.annotation_width_offset {
            return Err(ReadError {
                offset,
                failure: ReadFailure::AnnotationWidth,
            });
        }
        if let Some(offset) = self.first_content_omission {
            let cause = self
                .frame_failures
                .into_iter()
                .chain(self.opaque_items)
                .chain(
                    self.skipped_segments
                        .into_iter()
                        .map(|segment| segment.opener),
                )
                .chain(
                    self.reference_findings
                        .into_iter()
                        .map(|finding| ReadError {
                            offset: finding.at.offset,
                            failure: ReadFailure::References(finding),
                        }),
                )
                .find(|error| error.offset == offset);
            return Err(cause.unwrap_or(ReadError {
                offset,
                failure: ReadFailure::OmittedContent,
            }));
        }
        if let Some(damage) = self.framing_tail {
            return Err(ReadError {
                offset: damage.offset(),
                failure: ReadFailure::FramingTail {
                    damage,
                    cause: self.framing_tail_cause,
                },
            });
        }
        if let Some(recovery) = self.resynchronizations.first() {
            return Err(ReadError {
                offset: recovery.offset,
                failure: ReadFailure::RecoveredResync(*recovery),
            });
        }
        if let Some(recovery) = self.parity_recoveries.first() {
            return Err(ReadError {
                offset: recovery.damage.offset(),
                failure: ReadFailure::RecoveredParity(*recovery),
            });
        }
        if let Some(refusal) = self.recovery_refusal {
            return Err(ReadError {
                offset: refusal.offset,
                failure: ReadFailure::RecoveryRefused(refusal),
            });
        }
        if self.rdf.has_held_rows() || self.rdf.annotation_width_exceeded() {
            return Err(ReadError {
                offset: 0,
                failure: ReadFailure::OmittedContent,
            });
        }
        Ok(self)
    }

    /// Check every observed registry declaration before discarding file evidence.
    ///
    /// # Errors
    /// Returns the first missing, unreadable or noncurrent opener and its offset.
    /// Rejects an incomplete nested traversal. The offset in a named Bundle
    /// member is relative to that member and zero if no opener can be located.
    /// Outer framing, omitted content and signatures require their own checks.
    pub fn require_current_registry(&self) -> Result<(), ReadError> {
        self.check_registry(None)
    }

    pub(in crate::v2) fn check_registry(
        &self,
        append_prefix: Option<&[u8]>,
    ) -> Result<(), ReadError> {
        if let Some(offset) = self.check_openers(append_prefix)?
            && (!self.bundle_checked
                || self.item_refusal.is_some()
                || self.recovery_refusal.is_some())
        {
            return Err(ReadError {
                offset,
                failure: ReadFailure::UncheckedBundle,
            });
        }
        if let Some(error) = self
            .nested_bundle_reads
            .iter()
            .find_map(super::NestedBundleRead::registry_failure)
        {
            return Err(error);
        }
        Ok(())
    }

    // A shallow read establishes the outer openers only. Nested reads
    // share the traversal of their root and cannot start another one.
    pub(in crate::v2) fn current_openers(&self) -> Result<Option<usize>, ReadError> {
        self.check_openers(None)
    }

    fn check_openers(&self, append_prefix: Option<&[u8]>) -> Result<Option<usize>, ReadError> {
        let mut bundle_offset = None;
        for segment in self.segments_with_extents() {
            let failure = match segment.opener {
                Some(OpenerState::Unreadable(cause)) => {
                    if let Some(prefix) = append_prefix
                        && let Some(bytes) = prefix.get(segment.bytes.start..)
                        && let Ok(registry) = crate::v2::header::registry_before_damage(bytes)
                        && registry.get() == crate::v2::REGISTRY_VERSION
                    {
                        continue;
                    }
                    ReadFailure::Wire(cause)
                }
                Some(
                    OpenerState::Readable {
                        registry, profile, ..
                    }
                    | OpenerState::LinksUnavailable {
                        registry, profile, ..
                    },
                ) => {
                    if registry.get() == crate::v2::REGISTRY_VERSION {
                        if profile.is_some_and(|p| p.get() == crate::v2::Profile::Bundle as u64) {
                            bundle_offset.get_or_insert(segment.bytes.start);
                        }
                        continue;
                    }
                    ReadFailure::Registry(registry.get())
                }
                None => ReadFailure::MissingContent,
            };
            return Err(ReadError {
                offset: segment.bytes.start,
                failure,
            });
        }
        Ok(bundle_offset)
    }
}

pub(super) fn unopened_finding(
    error: &ReadError,
    input_length: usize,
    first_item_bytes: Option<usize>,
) -> Option<super::FileFinding> {
    use super::{FileFinding, framing_damage};
    match &error.failure {
        ReadFailure::Empty => Some(FileFinding::EmptyInput),
        ReadFailure::Generation(Generation::Unrecognized) => {
            first_item_bytes.map(|length| FileFinding::NotThisFormat { length })
        }
        ReadFailure::Generation(Generation::Unsupported(_)) => {
            first_item_bytes.map(|length| FileFinding::UnsupportedGeneration { length })
        }
        ReadFailure::Framing(_) if first_item_bytes.is_none() && error.offset == 0 => {
            framing_damage(error, input_length).map(FileFinding::Damage)
        }
        ReadFailure::ItemCapacity {
            limit,
            boundary,
            length,
        } => Some(FileFinding::ItemCount(ItemRefusal {
            offset: error.offset,
            boundary: *boundary,
            length: *length,
            limit: *limit,
            nesting: false,
        })),
        ReadFailure::ItemDepth { limit, .. } | ReadFailure::DetectionDepth { limit, .. }
            if *limit >= crate::v2::NESTING_LIMIT =>
        {
            Some(FileFinding::ItemCount(ItemRefusal {
                offset: error.offset,
                boundary: error.offset,
                length: 1,
                limit: *limit as u64,
                nesting: true,
            }))
        }
        _ => None,
    }
}

/// A segment whose complete items were framed without link or content checks.
#[derive(Debug)]
#[non_exhaustive]
pub struct SkippedSegment {
    /// File-relative segment ordinal.
    pub ordinal: u64,
    /// The opener's position and the reason the segment was skipped.
    pub opener: ReadError,
    /// Item count including the opener and each undelimitable region.
    pub items: usize,
    pub(super) opener_length: usize,
    pub(super) unreadable_resync_displaced: Option<bool>,
    pub(super) state: Option<OpenerState>,
}

/// A lineage finding at a segment opener.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum LineageFinding {
    /// A later segment begins a lineage without a predecessor.
    Begins,
    /// The declared previous head differs from the preceding segment's head.
    HeadMismatch,
    /// The declared ordinal has no preceding segment or is out of sequence.
    OrdinalMismatch,
}

/// The end of a readable GTS v2 file under P7 §1.2.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum FileEnd {
    /// The item limit prevented reading the rest of the file.
    NotRead,
    /// The input ends in an undelimitable region.
    Undelimitable,
    /// The input ends inside an item.
    Torn,
    /// The last segment holds no valid commit.
    #[default]
    NoCommit,
    /// Uncommitted ordinary material follows the last valid commit.
    AfterCommit,
    /// The last valid commit carries an authenticating signature.
    AtAuthenticatedCommit,
    /// The end is at a valid commit.
    AtValidCommit,
}

/// An unread suffix caused by the read-wide item limit, or the refusal of
/// the first item at depth `NESTING_LIMIT + 1` in a root of the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ItemRefusal {
    /// The first unread byte.
    pub offset: usize,
    /// The end of the readable bytes: the offset itself for an item count,
    /// and the start of the item holding the refused byte for a depth
    /// refusal.
    pub boundary: usize,
    /// Length of the unread suffix, or `1` for a depth refusal.
    pub length: usize,
    /// The caller's item limit, or the deepest depth admitted.
    pub limit: u64,
    /// Whether the refusal is for depth (P1 §6.3a, form 1) and not for the
    /// item count.
    pub nesting: bool,
}

impl From<ItemRefusal> for ReadError {
    fn from(item: ItemRefusal) -> Self {
        let ItemRefusal {
            offset,
            boundary,
            length,
            limit,
            nesting,
        } = item;
        let failure = if nesting {
            ReadFailure::NestingBound {
                limit,
                boundary,
                length,
            }
        } else {
            ReadFailure::ItemCapacity {
                limit,
                boundary,
                length,
            }
        };
        Self { offset, failure }
    }
}

impl ReadError {
    /// Storage for a fold or query spans frames and has no single byte offset.
    pub(super) fn fold_allocation(error: std::collections::TryReserveError) -> Self {
        Self {
            offset: 0,
            failure: error.into(),
        }
    }
}

impl From<RecoveryDepth> for ReadError {
    fn from(depth: RecoveryDepth) -> Self {
        let RecoveryDepth {
            offset,
            limit,
            cause,
            detection,
        } = depth;
        let required = limit.saturating_add(1);
        let failure = if detection {
            ReadFailure::DetectionDepth {
                required,
                limit,
                cause,
            }
        } else {
            ReadFailure::ItemDepth {
                required,
                limit,
                cause,
            }
        };
        Self { offset, failure }
    }
}

impl super::GraphReader<'_, '_> {
    pub(super) fn stop_at_wire_depth(&mut self, error: &ReadError, boundary: usize) -> bool {
        let ReadFailure::ItemDepth { limit, .. } = error.failure else {
            return false;
        };
        if limit < crate::v2::NESTING_LIMIT {
            return false;
        }
        self.graph.item_refusal = Some(ItemRefusal {
            offset: error.offset,
            boundary,
            length: 1,
            limit: limit as u64,
            nesting: true,
        });
        true
    }
}

impl FileEnd {
    pub(super) const fn wire_code(self) -> u8 {
        match self {
            Self::AtAuthenticatedCommit => 1,
            Self::AtValidCommit => 2,
            Self::AfterCommit => 3,
            Self::NoCommit => 4,
            Self::Torn => 5,
            Self::Undelimitable => 6,
            Self::NotRead => 7,
        }
    }

    pub(in crate::v2) const fn error_code(self) -> &'static str {
        match self {
            Self::NotRead => "not-read",
            Self::Undelimitable => "undelimitable",
            Self::Torn => "torn",
            Self::NoCommit => "no-commit",
            Self::AfterCommit => "after-commit",
            Self::AtAuthenticatedCommit => "at-authenticated-commit",
            Self::AtValidCommit => "at-valid-commit",
        }
    }

    pub(in crate::v2) const fn observe_uncommitted(&mut self) {
        if matches!(self, Self::AtAuthenticatedCommit | Self::AtValidCommit) {
            *self = Self::AfterCommit;
        }
    }

    pub(in crate::v2) const fn observe_commit(&mut self, authenticated: bool) {
        *self = if authenticated {
            Self::AtAuthenticatedCommit
        } else {
            Self::AtValidCommit
        };
    }
}

/// The checked signatures of an ordinary frame.
#[derive(Debug)]
#[non_exhaustive]
pub struct FrameSignatures {
    /// File-relative segment ordinal of the frame.
    pub segment: u64,
    /// Item position within the segment, counting the opener as zero.
    pub position: usize,
    /// File-relative byte offset of the frame.
    pub offset: usize,
    /// Signature results in their original record order.
    pub checks: Vec<SignatureCheck>,
}

/// A readable segment declares a profile outside the reader's implemented set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ProfileNotChecked {
    /// File-relative segment ordinal.
    pub segment: u64,
    /// File-relative byte offset of the opener.
    pub offset: usize,
    /// Declared profile code, including codes outside the profile registry.
    pub profile: NonZeroU64,
}

/// Commit coverage of one readable segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SegmentDurability {
    /// File-relative segment ordinal.
    pub segment: u64,
    /// Ordinary frames through the last valid commit, including the commit.
    pub committed_frames: u64,
    /// Counted ordinary frames after the last valid commit, or from the opener
    /// when no valid commit was found.
    pub uncommitted_tail: Option<UncommittedTail>,
}

/// Ordinary frames outside a segment's committed prefix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct UncommittedTail {
    /// Item position of the first counted frame, with the opener at zero.
    pub position: usize,
    /// Ordinary frames with an effective identifier, excluding indexes.
    pub count: u64,
}

/// The prefix check of an index encountered during a graph read.
#[derive(Debug)]
#[non_exhaustive]
pub struct GraphIndexCheck {
    /// Physical offset of the index frame.
    pub offset: usize,
    /// Prefix comparisons or the failure that prevented them.
    pub prefix: Result<IndexPrefixCheck, ReadFailure>,
    pub(super) fold_claims: Option<crate::v2::index::IndexFoldClaims>,
    pub(in crate::v2) declared_digest: Option<[u8; DIGEST_LENGTH]>,
}

/// A verified resync opener reached by scanning after framing failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Resynchronization {
    /// Byte offset of the accepted opener.
    pub offset: usize,
    /// Skipped bytes when the opener starts inside the failed item.
    pub damage: Option<FramingDamage>,
}

/// A verified parity frame reached after an undelimitable region.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ParityRecovery {
    /// Byte range skipped before the accepted parity frame.
    pub damage: FramingDamage,
    /// File offset of the parity frame that continued the segment.
    pub offset: usize,
    /// Whether the parity anchor differs from the preceding known head.
    pub detached: bool,
}

/// A recovery scan reached the total decoded-byte limit in a readable segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct RecoveryRefusal {
    /// File-relative ordinal of the segment whose recovery scan was refused.
    pub segment: u64,
    /// Item position where the candidate begins, counting the opener as zero.
    pub position: usize,
    /// Byte offset of the refused candidate.
    pub offset: usize,
    /// Encoded size of a parity candidate or the fixed resync charge.
    pub length: usize,
    /// Total decoded bytes including the refused charge, saturated at the wire limit.
    pub requested_total: u64,
}

/// The extent and kind of a framing break in the input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FramingDamage {
    /// Bytes that end inside an otherwise structurally valid CBOR item.
    TornTail {
        /// Byte offset of the torn item.
        offset: usize,
        /// Number of skipped bytes.
        length: usize,
    },
    /// Bytes that contain a structural CBOR violation.
    Undelimitable {
        /// Byte offset of the undelimitable item.
        offset: usize,
        /// Number of skipped bytes.
        length: usize,
    },
}

impl FramingDamage {
    pub(super) const fn offset(self) -> usize {
        match self {
            Self::TornTail { offset, .. } | Self::Undelimitable { offset, .. } => offset,
        }
    }
}

/// The declared media type and verified bytes of an embedded blob.
#[non_exhaustive]
pub struct VerifiedBlob<'a> {
    /// Offset of the frame carrying the unit, pack or recipe.
    pub(in crate::v2) offset: usize,
    /// Blob identity and length.
    pub name: ValueName,
    /// Media type from the declaration.
    pub media_type: Option<Cow<'a, str>>,
    /// Verified payload, borrowed for plain storage.
    pub bytes: Cow<'a, [u8]>,
    pub(super) protected: bool,
}

purrdf_hash::debug_non_exhaustive!(VerifiedBlob<'_> {});

impl Drop for VerifiedBlob<'_> {
    fn drop(&mut self) {
        if self.protected {
            super::Plaintext::wipe_owned(&mut self.bytes);
        }
    }
}

/// A graph read could not verify or interpret the item at this byte offset.
#[derive(Debug)]
pub struct ReadError {
    /// File-relative start of the affected item.
    pub offset: usize,
    /// The framing, verification or interpretation failure.
    pub failure: ReadFailure,
}

#[derive(Debug)]
pub(super) struct OpaqueItemLocation {
    pub(super) segment: u64,
    pub(super) position: usize,
    pub(super) offset: usize,
    pub(super) length: usize,
}

/// The reason an item could not be used to materialize a graph.
#[derive(Debug)]
#[non_exhaustive]
pub enum ReadFailure {
    /// No opener was found.
    Empty,
    /// The first item's generation cannot be read.
    Generation(Generation),
    /// The CBOR item could not be delimited.
    Framing(StructuralError),
    /// The item is outside the item count capacity.
    ItemCapacity {
        /// Number of admitted items.
        limit: u64,
        /// First unread byte.
        boundary: usize,
        /// Length of the unprocessed suffix in bytes.
        length: usize,
    },
    /// An item of a root of the wire stands deeper than the format admits.
    NestingBound {
        /// The deepest depth the format admits.
        limit: u64,
        /// Start of the enclosing item.
        boundary: usize,
        /// Number of refused bytes.
        length: usize,
    },
    /// The source stopped on an actual failed range request.
    SourceRead(SourceReadFailure),
    /// The caller's failed request does not follow the delivered prefix.
    InvalidSourceReadExtent {
        /// The supplied failed range.
        failure: SourceReadFailure,
        /// Number of bytes actually supplied to the reader.
        prefix_length: usize,
    },
    /// Generation detection needs more opener bytes than admitted.
    DetectionBytes {
        /// First encoded byte beyond the capacity.
        required: usize,
        /// Configured opener-byte ceiling.
        limit: usize,
        /// Native framing failure that led bounded recovery to this ceiling.
        cause: Option<StructuralError>,
    },
    /// Generation detection needs more nesting than admitted.
    DetectionDepth {
        /// First nesting depth beyond the capacity.
        required: usize,
        /// Configured nesting ceiling.
        limit: usize,
        /// Native structural refusal at the first excess opening item.
        cause: StructuralError,
    },
    /// A generation 2 item needs more nesting than admitted.
    ItemDepth {
        /// First nesting depth beyond the capacity.
        required: usize,
        /// Configured generation 2 item nesting ceiling.
        limit: usize,
        /// Native structural refusal at the first excess opening item.
        cause: StructuralError,
    },
    /// Generation detection needs more structural work than admitted.
    DetectionWork {
        /// Conservative work charge required by the opener.
        required: usize,
        /// Configured structural-work ceiling.
        limit: usize,
        /// Native framing failure that led bounded recovery to this ceiling.
        cause: Option<StructuralError>,
    },
    /// A generation 1 resource exceeded its explicit read capacity.
    FirstGenerationCapacity(crate::reader::GtsReadLimitError),
    /// A generation 1 opener exceeded the forward reader's retained prefix.
    FirstGenerationInput {
        /// Length of the original input observed so far.
        required: usize,
        /// Number of original input bytes supplied for this handoff.
        available: usize,
    },
    /// The item failed the structural classification rules.
    Classification(MalformedReason),
    /// A header or envelope field failed validation.
    Wire(WireError),
    /// The segment declares a registry outside the current file contract.
    Registry(u64),
    /// The reader could not establish the registries of all Bundle members.
    UncheckedBundle,
    /// The nested read ran out of capacity before establishing eligibility.
    NestedCapacity([u8; 32]),
    /// A Bundle at the depth limit has an unvisited descendant.
    NestedDepth([u8; 32]),
    /// The named Bundle member is not a framed generation 2 file.
    NestedFile([u8; 32]),
    /// A nested generation 2 opener violates its wire grammar.
    NestedWire {
        /// P4 digest of the nested file.
        digest: [u8; 32],
        /// Wire violation with its item-relative field offset.
        cause: WireError,
    },
    /// A nested generation 2 opener is missing or declares another registry.
    NestedRegistry {
        /// P4 digest of the nested file.
        digest: [u8; 32],
        /// Declared registry when the opener is readable.
        version: Option<u64>,
    },
    /// The link hash of a newer registry is unavailable.
    UnavailableHash(NonZeroU64),
    /// Lineage does not match the previous segment.
    Lineage,
    /// An item kind requires additional interpretation.
    Item(ItemKind),
    /// A frame type requires additional interpretation.
    Frame(FrameType),
    /// An unknown frame type in a newer registry.
    UnknownFrame(UnknownFrameType),
    /// The link to the preceding frame is broken.
    BrokenLink,
    /// The decoded payload failed verification.
    PayloadDamage(PayloadDamage),
    /// The payload could not be checked.
    PayloadRefusal(PayloadRefusal),
    /// The segment verifier could not complete a check.
    Segment(SegmentCheckError),
    /// Parity reconstruction could not run.
    ParityRepair(ParitySolveError),
    /// The commit disagrees with the computed prefix.
    Commit,
    /// The content of a verified frame is malformed or unavailable.
    Content(ContentError),
    /// The verification result has no content for this frame.
    MissingContent,
    /// The declared value relation requires ordered endpoints of one valid
    /// stored kind and identical endpoints for octets.
    InvalidValueRange,
    /// Isolating this segment did not reproduce its original admission.
    SegmentOwnFold(u64),
    /// The requested whole-read canonical and labelling report could not run.
    Labelling(Box<ReadLabellingError>),
    /// The read ended at a failed debit of its work budget or at the caller's
    /// signal, and returns no result.
    Stopped(ReadStop),
    /// The report for the nested read could not be retained.
    BundleReport(thin_rust_error::IoFailure),
    /// The work receipt disagrees with the allowance supplied to the reader.
    BundleCharge {
        /// P7 capacity field being deducted.
        field: &'static str,
        /// Amount available to the read.
        allowance: u64,
        /// Amount charged by the read.
        charged: u64,
    },
    /// A borrowed nested blob lies outside the bytes of its parent read.
    BundleBlobRange,
    /// Some definitions could not be read.
    Definitions(DefinitionFindings),
    /// Some rows could not be resolved.
    Rows(RowFindings),
    /// Some bindings or suppression entries could not be resolved.
    References(ReferenceFindings),
    /// The annotation multiplicity is wider than the wire format.
    AnnotationWidth,
    /// The declared unit or blob identity disagrees with its decoded bytes.
    BlobDigest,
    /// No verified unit was available to a recipe entry.
    MissingUnit(ValueName),
    /// The recipe entry's length disagrees with the unit it names.
    UnitLength(ValueName),
    /// The recipe or value exceeds the remaining rebuild capacity.
    RebuildCapacity(ValueName),
    /// The graph could not retain the verified content.
    Fold(FoldError),
    /// No segment key was available for this frame.
    SegmentKeyUnavailable,
    /// This read exhausted the failed-opening count for this key.
    FailedOpenings,
    /// An authenticated opening failed or its host refused an operation.
    Seal(crate::v2::sealing::SealError),
    /// An ML-DSA verification operation could not complete.
    Signature(crate::mldsa65::Error),
    /// A strict RDF projection cannot use a recovered resync prefix.
    RecoveredResync(Resynchronization),
    /// A strict RDF projection cannot use a prefix with a parity resumption.
    RecoveredParity(ParityRecovery),
    /// A strict RDF projection cannot use a prefix with a refused recovery.
    RecoveryRefused(RecoveryRefusal),
    /// A strict RDF projection requires the file to end at an item boundary.
    FramingTail {
        /// The unchecked range of the supplied input.
        damage: FramingDamage,
        /// The native CBOR framing failure, when the reader observed it.
        cause: Option<StructuralError>,
    },
    /// The graph records an omission without a more specific retained cause.
    OmittedContent,
    /// A frame needs earlier payloads, which a direct-only forward reader
    /// does not keep.
    DirectOnly {
        /// Byte offset of the refused frame.
        offset: u64,
        /// Frame property that caused the refusal.
        reason: crate::v2::forward::DirectOnlyRefusal,
    },
    /// A previous feed failed and ended the forward stream.
    ForwardStopped,
    /// The total byte length of the forward source exceeds the wire position range.
    ForwardInputTooLong,
    /// The allocator refused a shared dictionary selection entry.
    DictionarySelectionAllocation(purrdf_lex::allocation::SharedAllocError),
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "GTS graph read at byte {}: {}",
            self.offset, self.failure
        )
    }
}

impl fmt::Display for ReadFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ItemCapacity{limit,..}=>write!(f,"ItemCapacity({limit})"),
            Self::NestingBound{limit,..}=>write!(f,"NestingBound {{ limit: {limit} }}"),
            Self::Framing(error) => error.fmt(f),
            Self::InvalidValueRange => f.write_str(
                "supply ordered, representable endpoints of the same stored kind and identical octets for a byte comparison",
            ),
            Self::SourceRead(failure) => write!(
                f,
                "the source could not deliver {} bytes at offset {}",
                failure.length, failure.offset,
            ),
            Self::InvalidSourceReadExtent {
                failure,
                prefix_length,
            } => write!(
                f,
                "the failed {}-byte range at offset {} does not follow the {}-byte prefix",
                failure.length, failure.offset, prefix_length,
            ),
            Self::Wire(error) => error.fmt(f),
            Self::Segment(error) => error.fmt(f),
            Self::ParityRepair(error) => error.fmt(f),
            Self::Content(error) => error.fmt(f),
            Self::Fold(error) => error.fmt(f),
            Self::Labelling(error) => error.fmt(f),
            Self::Stopped(stop) => stop.fmt(f),
            Self::BundleReport(error) => error.fmt(f),
            Self::BundleCharge {
                field,
                allowance,
                charged,
            } => {
                write!(
                    f,
                    "Bundle read charged {charged} against {field} allowance {allowance}"
                )
            }
            Self::BundleBlobRange => f.write_str("nested blob does not lie in its source"),
            Self::Signature(error) => error.fmt(f),
            Self::Seal(error) => error.fmt(f),
            Self::Registry(version) => {
                write!(f, "GTS generation 2 requires registry 3, found {version}")
            }
            Self::UncheckedBundle => {
                f.write_str("verify the Bundle with profile checks and all member bytes available")
            }
            Self::NestedCapacity(digest) => write!(
                f,
                "insufficient read capacity for Bundle member {}",
                purrdf_hash::hex::Lower(digest)
            ),
            Self::NestedDepth(digest) => write!(
                f,
                "Bundle member {} has a descendant beyond the nesting limit",
                purrdf_hash::hex::Lower(digest)
            ),
            Self::NestedFile(digest) => write!(
                f,
                "Bundle member {} is not a framed generation 2 file",
                purrdf_hash::hex::Lower(digest)
            ),
            Self::NestedWire { digest, cause } => write!(
                f,
                "invalid opener in Bundle member {} ({cause})",
                purrdf_hash::hex::Lower(digest)
            ),
            Self::NestedRegistry { digest, version } => {
                write!(
                    f,
                    "nested GTS file {} requires registry 3",
                    purrdf_hash::hex::Lower(digest)
                )?;
                if let Some(version) = version {
                    write!(f, ", found {version}")?;
                }
                Ok(())
            }
            Self::UnavailableHash(algorithm) => {
                write!(
                    f,
                    "the segment uses unavailable link hash algorithm {algorithm}"
                )
            }
            Self::RecoveredResync(_) => {
                f.write_str("the RDF fold omits material before a resync opener")
            }
            Self::RecoveredParity(_) => {
                f.write_str("the RDF fold omits material before a parity resumption")
            }
            Self::RecoveryRefused(_) => f.write_str("the decoded-byte limit prevented recovery"),
            Self::FramingTail {
                damage: FramingDamage::TornTail { .. },
                ..
            } => f.write_str("the file ends inside an item"),
            Self::FramingTail {
                damage: FramingDamage::Undelimitable { .. },
                ..
            } => f.write_str("the file ends with undelimitable bytes"),
            Self::OmittedContent => f.write_str("the RDF fold omits content"),
            Self::FirstGenerationInput {
                required,
                available,
            } => write!(
                f,
                "generation 1 handoff needs {required} original input bytes, received {available}"
            ),
            Self::DirectOnly { offset, reason } => {
                write!(f, "the direct-only GTS stream refuses {reason} at byte {offset}")
            }
            Self::ForwardStopped => f.write_str("a previous feed ended the forward stream"),
            Self::ForwardInputTooLong => {
                f.write_str("the forward source exceeds the 64-bit GTS byte position range")
            }
            Self::DictionarySelectionAllocation(cause) => cause.fmt(f),
            Self::SegmentOwnFold(segment) => {
                write!(
                    f,
                    "the own fold of segment {segment} disagrees with the original admission"
                )
            }
            failure => write!(f, "{failure:?}"),
        }
    }
}

impl std::error::Error for ReadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.failure.source()
    }
}

impl std::error::Error for ReadFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Framing(error) => Some(error),
            Self::Wire(error) | Self::NestedWire { cause: error, .. } => Some(error),
            Self::Segment(error) => Some(error),
            Self::ParityRepair(error) => Some(error),
            Self::Content(error) => Some(error),
            Self::Fold(error) => Some(error),
            Self::Labelling(error) => Some(error.as_ref()),
            Self::BundleReport(error) => Some(error),
            Self::DictionarySelectionAllocation(error) => Some(error),
            Self::Signature(error) => Some(error),
            Self::Seal(error) => Some(error),
            Self::DetectionDepth { cause, .. } | Self::ItemDepth { cause, .. } => Some(cause),
            Self::DetectionBytes {
                cause: Some(cause), ..
            }
            | Self::DetectionWork {
                cause: Some(cause), ..
            }
            | Self::FramingTail {
                cause: Some(cause), ..
            } => Some(cause),
            Self::FirstGenerationCapacity(error) => Some(error),
            Self::PayloadDamage(PayloadDamage::DecodeFailed(error)) => Some(error),
            _ => None,
        }
    }
}
