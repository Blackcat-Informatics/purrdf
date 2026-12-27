// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

#![expect(
    clippy::result_large_err,
    reason = "preserve native failure data without allocating on the refusal path"
)]

use core::num::NonZeroU64;
use core::ops::Range;
use std::borrow::Cow;
use std::collections::VecDeque;

use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};
use purrdf_lex::allocation::try_boxed;
use purrdf_lex::cbor::{DecodeErrorKind, StructuralError};

use super::canonical::{ReadContentLabelling, ReadLabellingError};
use super::forward::{FrameFold, OpaqueReason, OpenerState};
use super::index::{IndexContent, PredicateCounts, StorageIndex};
use super::parity::{ParityResumption, ParityStream};
use super::payload::CandidateRefusal;
use super::rdf::RowScope;
use super::references::{
    FrameLocation, FrameOwners, PendingReferences, ReferenceClaims, ReferenceFindings,
    ReferenceFold,
};
use super::signature::{AuthenticationProgress, SignatureScope};
use super::stored_reference::{DirectPayloads, Observed, ObservedPayload, WithHeld};
use super::{
    CanonicalLabellingCheck, CanonicalStructureCheck, CommitCheck, ContentError, DIGEST_LENGTH,
    FoldError, FormedBudget, FrameCheck, FrameEnvelope, FrameField, FrameType, Generation, Header,
    IndexStorageFinding, IndexStorageItem, Item, ItemKind, LinkState, MalformedReason, ParityCheck,
    ParityFinding, PayloadBudget, PayloadCapacity, PayloadDamage, PayloadRefusal, PayloadState,
    RESYNC_MAX_BYTES, RdfFold, ResyncCandidate, ResyncRefusal, ResyncScan, Row,
    SegmentAuthentication, SegmentCheckError, SegmentDictionary, SegmentFrame, SegmentVerifier,
    SignatureInputs, StoredState, ValueStore, WireError,
};
use crate::{FastMap, model::Graph};

mod append;
#[cfg(test)]
mod append_tail_tests;
pub(super) use append::{check_append_registry, read_for_append};
pub(super) mod blob;
pub(in crate::v2) mod bundle;
pub use bundle::{BundleCheck, BundleWriteProblem, NestedBundleRead};
mod entry;
pub use entry::{
    read_core_with_dispatch, read_core_with_failed_source, read_core_with_file_outcome,
    read_profile_with_dispatch, read_second_only_with_file_outcome, read_second_profile,
    read_v2_with_failed_source, read_with_file_outcome,
};
mod error_inspection;
pub(in crate::v2) mod file_findings;
mod frame_wire;
mod labelling_size;
mod ordered;
mod orphan;
mod outcome;
mod own_segment;
pub(super) use orphan::read_for_orphan_close;
pub(super) mod adjacency_sources;
mod binding_query;
pub use binding_query::{BindingCoverage, BindingQuery, BindingSelection, SourceRestriction};
mod definition_query;
pub use definition_query::{DefinitionOccurrence, DefinitionQuery, DefinitionSelection};
pub(super) mod binding_sources;
pub(super) mod dictionary_sources;
mod references;
pub(in crate::v2) mod report_file;
mod report_frame;
pub(in crate::v2) mod report_header;
mod report_records;
mod resync;
mod sealing;
pub(super) mod source_selection;
pub(super) mod source_terms;
pub use statement_query::{
    StatementMatches, StatementOccurrence, StatementPattern, StatementQuery, StatementQueryRead,
    StatementRestriction, StatementTest,
};
mod state;
pub(super) mod statement_query;
pub(super) mod statement_sources;
pub(super) mod substrings;
pub(super) mod summary_read;
pub(super) mod suppression_sources;
pub(super) mod typed_value_sources;
mod work;

pub use substrings::{
    AttachmentRead, AttachmentStatus, SubstringCoverage, SubstringDecision, SubstringPlan,
    SubstringPlanBatchError, SubstringProbe, SubstringSearch, SubstringTarget, SubstringVisit,
    WholeSubstringRead,
};
pub(crate) use work::observe;
pub use work::{BudgetResource, ReadStop, ReadStopped, ReadWork, StageTag, StoppedChild};
pub(in crate::v2) use work::{Credit, Outcome, Plaintext, Refusal, Spent};

use blob::{BlobClaim, RebuildBudget, UnitUsage};
pub use blob::{BlobEntry, ExternalBlob, RebuildResult, RebuildState, UnreferencedUnit};
pub use file_findings::{FileFinding, SourceReadFailure, UnopenedFile, UnprotectedTail};
pub(in crate::v2) use frame_wire::FrameProfileFacts;
pub use frame_wire::{FrameWireFindings, FrameWireResult, PayloadOutcome, PayloadUnchecked};
use labelling_size::LabellingSize;
pub use ordered::OrderedContent;
pub use outcome::{
    FileEnd, FrameSignatures, FramingDamage, GraphIndexCheck, ItemRefusal, LineageFinding,
    ParityRecovery, ProfileNotChecked, ReadError, ReadFailure, RecoveryRefusal, Resynchronization,
    SegmentDurability, SkippedSegment, UncommittedTail, VerifiedBlob,
};
use outcome::{OpaqueItemLocation, unopened_finding};
pub(super) use own_segment::OwnSegment;
use own_segment::OwnSegments;
pub use own_segment::SegmentExtent;
pub use references::Visibility;
pub(super) use references::VisibilityProgress;
pub use report_file::ForwardSegmentReport;
pub use report_frame::{FrameRecordFinding, FrameRecordParts, PayloadDamageReason};
use resync::PastChecks;
pub use resync::{MarkLimits, ResyncOpener, ResyncPast, ResyncReach};
pub(super) use resync::{MarkedFolds, ScopeTotal, past_outcome};
pub use state::StateFold;
use state::{RunStart, StateSource};

#[cfg(test)]
pub(in crate::v2) use work::ObservedDebit;

/// Generation-neutral bounds applied before an opener selects its reader.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DetectionCapacity {
    /// Maximum encoded bytes in the opening item.
    pub encoded_opener_bytes: usize,
    /// The deepest item depth admitted while delimiting the opener. The
    /// root is depth 1, and a scalar leaf counts. A value above the format
    /// bound of 1024 is read as 1024, and a refusal at that bound is the
    /// typed depth finding.
    pub nesting_depth: usize,
    /// Maximum structural work. A complete opener charges
    /// [`Self::OPENER_WORK_PER_BYTE`] units per encoded byte; damaged-prefix
    /// recovery charges [`Self::RECOVERY_WORK_PER_BYTE`] units per scanned byte.
    pub work: usize,
}

impl DetectionCapacity {
    /// Delimiting, tagged-child inspection and generation inspection.
    pub const OPENER_WORK_PER_BYTE: usize = 3;
    /// Pattern matching plus worst-case candidate parsing for one recovery byte.
    pub const RECOVERY_WORK_PER_BYTE: usize = RESYNC_MAX_BYTES * 2 + 3;

    /// Conservative work charge for scanning this many damaged-prefix bytes.
    pub const fn recovery_work(bytes: usize) -> usize {
        bytes.saturating_mul(Self::RECOVERY_WORK_PER_BYTE)
    }

    /// Whether opener detection has finite ceilings in every dimension.
    #[must_use]
    pub const fn is_finite(self) -> bool {
        self.encoded_opener_bytes != usize::MAX
            && self.nesting_depth != usize::MAX
            && self.work != usize::MAX
    }
}

impl Default for DetectionCapacity {
    fn default() -> Self {
        Self {
            encoded_opener_bytes: 64 * 1024 * 1024,
            nesting_depth: super::NESTING_LIMIT,
            work: 192 * 1024 * 1024,
        }
    }
}

/// Limits for materializing a generation 2 RDF graph.
#[derive(Clone, Copy, Debug)]
pub struct ReadCapacity {
    /// Maximum stored and decoded payload lengths.
    pub payload: PayloadCapacity,
    /// Maximum total bytes copied by front coding.
    pub formed_bytes: u64,
    /// Maximum total bytes admitted for recipe and value rebuilds.
    pub rebuilt_bytes: u64,
    /// Maximum number of CBOR items delimited.
    pub items: u64,
}

impl ReadCapacity {
    /// Whether graph materialization has finite ceilings in every dimension.
    #[must_use]
    pub const fn is_finite(self) -> bool {
        self.payload.is_finite()
            && self.formed_bytes != u64::MAX
            && self.rebuilt_bytes != u64::MAX
            && self.items != u64::MAX
    }
}

impl Default for ReadCapacity {
    fn default() -> Self {
        Self {
            payload: PayloadCapacity {
                stored_bytes_per_frame: 1 << 26,
                decoded_bytes_per_frame: 1 << 26,
                decoded_bytes_per_read: 1 << 36,
            },
            formed_bytes: 1 << 37,
            rebuilt_bytes: 1 << 37,
            items: 1 << 26,
        }
    }
}

/// Complete limits for generation detection and the selected graph reader.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct ReadLimits {
    /// Bounds shared by every generation before dispatch.
    pub detection: DetectionCapacity,
    /// Complete generation 1 read contract when the opener delegates to the
    /// legacy graph reader.
    pub first_generation: crate::reader::GtsReadLimits,
    /// Generation 2 graph materialization limits.
    pub second_generation: ReadCapacity,
    /// The deepest item depth admitted while delimiting a generation 2
    /// item. The root is depth 1, and a scalar leaf counts. A value above the
    /// format bound of 1024 is read as 1024, and a refusal at that bound is
    /// the typed depth finding. A smaller value is a hard caller refusal.
    pub second_generation_nesting_depth: usize,
    /// Collect the content digests and canonical checks during the whole read.
    pub labelling: Option<ReadLabellingLimits>,
    /// The labelling and cryptographic credits of the work budget.
    pub work: ReadWork,
}

impl Default for ReadLimits {
    fn default() -> Self {
        Self {
            detection: DetectionCapacity::default(),
            first_generation: crate::reader::GtsReadLimits::DEFAULT,
            second_generation: ReadCapacity::default(),
            second_generation_nesting_depth: super::NESTING_LIMIT,
            labelling: None,
            work: ReadWork::default(),
        }
    }
}

impl ReadLimits {
    /// Whether generation detection and every selected reader have finite
    /// ceilings, including both credits of [`ReadLimits::work`]. A caller that
    /// wants no ceiling sets `work.labelling_units` or `work.cryptographic_units`
    /// to `u64::MAX`, and this is then `false`.
    #[must_use]
    pub const fn is_finite(self) -> bool {
        self.detection.is_finite()
            && self.first_generation.is_finite()
            && self.second_generation.is_finite()
            && self.second_generation_nesting_depth != usize::MAX
            && self.work.labelling_units != u64::MAX
            && self.work.cryptographic_units != u64::MAX
            && match self.labelling {
                Some(limits) => limits.is_finite(),
                None => true,
            }
    }
}

/// Labelling limits for an evidence-bearing generation 2 whole read.
#[derive(Clone, Copy, Debug)]
pub struct ReadLabellingLimits {
    /// Maximum lines admitted for each fold before lowering.
    pub lines_per_fold: u64,
    /// Cumulative labelled weight across the own folds and the file fold.
    pub bytes_per_read: u64,
}

impl Default for ReadLabellingLimits {
    fn default() -> Self {
        Self {
            lines_per_fold: 1 << 26,
            bytes_per_read: 1 << 37,
        }
    }
}

impl ReadLabellingLimits {
    /// Whether every requested labelling dimension has a finite ceiling. The
    /// whole-read labelling credit `ReadLimits::work.labelling_units` bounds
    /// the labelling work, and [`ReadLimits::is_finite`] requires it to be
    /// finite.
    #[must_use]
    pub const fn is_finite(self) -> bool {
        self.lines_per_fold != u64::MAX && self.bytes_per_read != u64::MAX
    }
}

/// A GTS file decoded into the graph model of its generation.
#[derive(Debug)]
#[non_exhaustive]
#[allow(
    clippy::large_enum_variant,
    reason = "the public variants return their graph by value without an extra allocation"
)]
pub enum ReadGraph<'a> {
    /// The legacy reader's original result, including its diagnostics.
    First(Graph),
    /// The resolved GTS v2 RDF lines and blob declarations.
    Second(RdfGraph<'a>),
}

/// The graph or the file finding when a whole slice read opens no segments.
#[derive(Debug)]
#[non_exhaustive]
#[allow(
    clippy::large_enum_variant,
    reason = "retain the native read result by value without allocating on success"
)]
pub enum WholeFileRead<'a, 'keys> {
    /// The native reader result, including the unchanged first-generation result.
    Opened(OpenedFile<'a, 'keys>),
    /// The file-level dispatch or framing finding when no segment was opened.
    Unopened(UnopenedFile<'keys>),
}

/// A native whole-file result and the inputs used to obtain it.
#[derive(Debug)]
#[non_exhaustive]
pub struct OpenedFile<'a, 'keys> {
    /// The whole reader's result, without translation between generations.
    pub graph: ReadGraph<'a>,
    header: report_header::ReportHeader<'keys>,
    /// The cryptographic credit spent by the key-input schedule of this read.
    key_input_spent: u64,
}

/// P7 work charged by a shallow whole read. Unlike the delivered fold,
/// the receipt also includes work preceding an item or source refusal.
#[derive(Debug, Default, Clone, Copy)]
struct WholeReadCharge {
    items: u64,
    decoded: u64,
    rebuilt: u64,
    formed: u64,
    labelled: u64,
    /// The labelling credit spent.
    labelling_units: u64,
    /// The cryptographic credit spent.
    cryptographic_units: u64,
}

impl WholeReadCharge {
    /// Reduce only the read-wide fields shared with nested readers.
    fn deduct_from(&self, mut limits: ReadLimits) -> Result<ReadLimits, ReadFailure> {
        let deduct = |allowance: u64, charged: u64, field| {
            allowance
                .checked_sub(charged)
                .ok_or(ReadFailure::BundleCharge {
                    field,
                    allowance,
                    charged,
                })
        };
        let capacity = &mut limits.second_generation;
        capacity.items = deduct(capacity.items, self.items, "items_per_read")?;
        capacity.payload.decoded_bytes_per_read = deduct(
            capacity.payload.decoded_bytes_per_read,
            self.decoded,
            "decoded_bytes_per_read",
        )?;
        capacity.rebuilt_bytes = deduct(
            capacity.rebuilt_bytes,
            self.rebuilt,
            "rebuilt_bytes_per_read",
        )?;
        capacity.formed_bytes =
            deduct(capacity.formed_bytes, self.formed, "formed_bytes_per_read")?;
        limits.work.labelling_units = deduct(
            limits.work.labelling_units,
            self.labelling_units,
            "labelling_units",
        )?;
        limits.work.cryptographic_units = deduct(
            limits.work.cryptographic_units,
            self.cryptographic_units,
            "cryptographic_units",
        )?;
        if let Some(labelling) = &mut limits.labelling {
            labelling.bytes_per_read = deduct(
                labelling.bytes_per_read,
                self.labelled,
                "labelled_bytes_per_read",
            )?;
        }
        Ok(limits)
    }
}

/// The RDF and blob declaration projection of a generation 2 file.
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct RdfGraph<'a> {
    /// File-relative segment ordinal and opener offset of a canonical header in a segment with keys or seals.
    pub sealed_canonical_headers: Vec<(u64, usize)>,
    /// Readable RDF terms and resolved RDF lines. Empty after an item refusal.
    pub rdf: RdfFold,
    /// Clear frame offsets that refer to verified units available only from a sealed pack.
    pub seal_scope_violations: Vec<usize>,
    /// Private indexes whose claims or placement differ from opened packs.
    pub sealed_member_findings: Vec<super::sealing::MemberFinding>,
    /// Segment-local key-table and recipient findings in file order.
    pub key_findings: Vec<(u64, super::sealing::KeyFinding)>,
    /// Where the supplied bytes end relative to framing and commits.
    pub end: FileEnd,
    /// Independent wire checks of the retained frames, in file order.
    pub frame_wire: Vec<FrameWireResult>,
    /// Independent envelope findings, kept in file and item order.
    pub frame_wire_findings: Vec<FrameWireFindings>,
    frame_content_observations: Vec<(usize, FrameRecordFinding)>,
    pub(super) summaries: Vec<super::summary::SummaryEvidence<'a>>,
    substrings: Option<Box<substrings::Substrings<'a>>>,
    summary_rows: Option<Vec<summary_read::SummaryRow>>,
    source_indexes: Option<(
        binding_sources::SourceFamilies,
        Vec<binding_sources::SourceEvidence<'a>>,
    )>,
    statement_rows: Option<statement_query::StatementRows>,
    definition_frames: Option<Box<definition_query::DefinitionCapture>>,
    /// Number of opaque frames, omitted items and framing regions in the checked prefix.
    pub left_out: u64,
    /// Verified blob declarations in file order. Empty after an item refusal.
    pub blobs: Vec<VerifiedBlob<'a>>,
    pub(super) private_members: sealing::PrivateMembers,
    /// References to named blobs declared without inline bytes. Empty after an item refusal.
    pub external_blobs: Vec<ExternalBlob<'a>>,
    /// Folded blob declarations grouped by name, including blobs without verified bytes.
    pub blob_set: Vec<BlobEntry<'a>>,
    /// Frame offsets of declarations that disagree with their blob entry's minimum length.
    pub blob_length_conflicts: Vec<usize>,
    /// Recipe and value rebuild outcomes in declaration order.
    pub rebuilds: Vec<RebuildResult>,
    /// Chunk declarations with no reference in their segment, in file order.
    pub unreferenced_units: Vec<UnreferencedUnit>,
    damaged_unit_offsets: Vec<usize>,
    /// File offsets of terms frames whose canonical order declaration fails.
    pub term_order_violations: Vec<usize>,
    /// File offsets of row frames whose declared order differs from their rows.
    pub row_order_violations: Vec<usize>,
    /// File offsets whose stored check differs from the compressed bytes.
    pub stored_digest_mismatches: Vec<usize>,
    /// Findings for opaque frames, unavailable rebuilds and held rows.
    pub frame_failures: Vec<ReadError>,
    /// Complete items that could not be classified in their segment.
    pub opaque_items: Vec<ReadError>,
    opaque_item_locations: Vec<OpaqueItemLocation>,
    /// Opener offsets and declared versions of segments with newer registries.
    pub unsupported_registries: Vec<(usize, NonZeroU64)>,
    /// Declared profiles that the reader does not check, in segment order.
    pub unchecked_profiles: Vec<ProfileNotChecked>,
    /// Installed profile checks, independent of declarations in the file.
    pub profile_capabilities: &'static [super::ProfileCapability],
    /// Failed profile checks in segment and item order.
    pub profile_violations: Vec<super::ProfileViolation>,
    pub(super) profile_suppressions: u64,
    pub(super) profile_declarations: Vec<super::profile::ProfileDeclaration>,
    pub(super) canonical_claim: bool,
    pub(super) claimed_segments: Vec<u64>,
    pub(super) canonical_labels: Vec<(super::TermId, usize)>,
    pub(super) pack_regions: Vec<(usize, super::canonical::PackRegion)>,
    /// Segments whose opener prevents link and content checks.
    pub skipped_segments: Vec<SkippedSegment>,
    /// Lineage findings at segment openers in file order.
    pub lineage_findings: Vec<(usize, LineageFinding)>,
    /// Frame offsets where an earlier unsupported critical value stopped the fold.
    pub stopped_frames: Vec<usize>,
    /// Scanned resync openers and the framing damage before them, in file order.
    pub resynchronizations: Vec<Resynchronization>,
    /// Decoded resync openers and their independent past checks, in file order.
    pub resync_openers: Vec<ResyncOpener>,
    /// Damaged regions ended by verified parity frames, in file order.
    pub parity_recoveries: Vec<ParityRecovery>,
    /// The first recovery candidate refused by the total decoded-byte budget.
    pub recovery_refusal: Option<RecoveryRefusal>,
    /// Trailing bytes of the input with no accepted recovery point in the final segment.
    pub framing_tail: Option<FramingDamage>,
    /// The first position left unread when the item limit is reached.
    pub item_refusal: Option<ItemRefusal>,
    // The source request and last admitted segment boundary are distinct.
    failed_source: Option<(SourceReadFailure, usize)>,
    /// Commits that cannot verify the ordinary prefix across a parity recovery.
    pub interrupted_commits: Vec<(usize, CommitCheck)>,
    /// Commit checks that failed on a fully walked ordinary prefix.
    pub invalid_commits: Vec<(usize, CommitCheck)>,
    /// Parity diagnostics and repair outcomes, followed by each segment's tail.
    pub parity_findings: Vec<ParityFinding>,
    /// A repaired copy when any span passes verification.
    pub repaired: Option<Vec<u8>>,
    /// Closing or intermediate index checks in file order.
    pub index_checks: Vec<GraphIndexCheck>,
    /// False or misplaced offsets items and locators.
    pub index_storage_findings: Vec<IndexStorageFinding>,
    /// Complete native catalog publications and the immutable prefix length at each locator.
    pub snapshot_publications: Vec<(u64, super::snapshot::SnapshotCatalog)>,
    /// Signature checks on retained frames, in file order.
    pub signatures: Vec<FrameSignatures>,
    /// Authentication of each readable segment, in file order.
    pub segment_authentication: Vec<SegmentAuthentication>,
    /// Commit coverage and uncommitted tails of readable segments, in file order.
    pub segment_durability: Vec<SegmentDurability>,
    first_content_omission: Option<usize>,
    // A folded blob declaration survives a missing unit or failed rebuild.
    // Its body is unavailable, but the reference and suppression records
    // remain usable by a metadata consumer.
    first_incomplete_blob: Option<usize>,
    framing_tail_cause: Option<StructuralError>,
    annotation_width_offset: Option<usize>,
    /// Bindings, suppression entries and their file-wide resolutions.
    pub references: ReferenceFold,
    /// Row admission findings for binding and suppression frames.
    pub reference_findings: Vec<ReferenceFindings>,
    /// Suppression visibility over the retained items, including a checked prefix.
    pub visibility: Visibility,
    labelling_size: Option<u128>,
    read_labelling: Option<Box<ReadContentLabelling>>,
    pub(super) append_tail: AppendReadTail,
    recovery_unchecked: bool,
    whole_read_charge: WholeReadCharge,
    whole_read_limits: ReadLimits,
    orphan_close: Option<Box<orphan::ClosingPrefix>>,
    bundle_checked: bool,
    nested_bundle_reads: Vec<NestedBundleRead>,
    ordinary_folds: Vec<Option<bool>>,
    readable_openers: Vec<(u64, Range<usize>, OpenerState)>,
    own_segments: OwnSegments<'a>,
    state_source: StateSource<'a>,
    // Set only while replaying a selected P12 release commit.
    operations: Option<super::state::operations::Operations<'a>>,
}

/// Evidence needed by the segment appender that is not present in P7 output.
#[derive(Debug, Default)]
pub(super) struct AppendReadTail {
    pub(super) last_segment: Option<([u8; DIGEST_LENGTH], Option<u64>)>,
    #[cfg(test)]
    pub(super) complete: bool,
    pub(super) filled: Option<FilledAppendTail>,
    pub(super) changed_healing_witness: bool,
}

/// The extension and the recovery evidence settled before it was applied.
#[derive(Debug)]
pub(super) struct FilledAppendTail {
    pub(super) start: u64,
    pub(super) filler: usize,
    pub(super) resynchronizations: usize,
    pub(super) parity_recoveries: usize,
}

#[derive(Debug)]
pub(crate) enum ReportError {
    Allocation(std::collections::TryReserveError),
    Io(std::io::Error),
}

thin_rust_error::variant_from!(ReportError { Allocation(std::collections::TryReserveError), Io(std::io::Error) });

impl From<ReportError> for std::io::Error {
    fn from(error: ReportError) -> Self {
        match error {
            ReportError::Allocation(cause) => report_file::allocation(cause),
            ReportError::Io(cause) => cause,
        }
    }
}

pub(crate) enum ConversionRead {
    Capacity,
    Mismatch,
    Verified([u8; DIGEST_LENGTH]),
}

impl RdfGraph<'_> {
    pub(crate) fn conversion_read(&self) -> Result<ConversionRead, ReportError> {
        if self.item_refusal.is_some()
            || self.frame_wire.iter().any(|frame| {
                frame.payload == PayloadOutcome::Unchecked(PayloadUnchecked::ExceedsCapacity)
            })
            || self
                .rebuilds
                .iter()
                .any(|rebuild| matches!(rebuild.state, RebuildState::Refused { .. }))
            || self.frame_failures.iter().any(|failure| {
                matches!(
                    failure.failure,
                    ReadFailure::Content(ContentError::FormedCapacity(_))
                )
            })
        {
            return Ok(ConversionRead::Capacity);
        }
        let Some(report) = self.read_labelling() else {
            return Ok(ConversionRead::Mismatch);
        };
        let [segment] = report.segments.as_slice() else {
            return Ok(ConversionRead::Mismatch);
        };
        let segment_digest = match segment.content_digest {
            Ok(Some(digest)) => digest,
            Ok(None) => return Ok(ConversionRead::Mismatch),
            Err(_) => return Ok(ConversionRead::Capacity),
        };
        let file = match &report.file {
            Ok(Some(file)) => file,
            Ok(None) => return Ok(ConversionRead::Mismatch),
            Err(_) => return Ok(ConversionRead::Capacity),
        };
        let Some(file_digest) = file.content_digest else {
            return Ok(ConversionRead::Mismatch);
        };
        let canonical = &segment.canonical;
        if canonical.structure == CanonicalStructureCheck::ExceedsCapacity
            || matches!(
                canonical.labelling,
                CanonicalLabellingCheck::Unchecked(
                    crate::v2::CanonicalLabellingUnchecked::ExceedsCapacity
                        | crate::v2::CanonicalLabellingUnchecked::LabellingRefused
                )
            )
        {
            return Ok(ConversionRead::Capacity);
        }
        if !canonical.claimed
            || canonical.structure != CanonicalStructureCheck::Verified
            || canonical.labelling != CanonicalLabellingCheck::Verified
            || segment_digest != file_digest
            || !matches!(self.visibility, Visibility::Complete { .. })
        {
            return Ok(ConversionRead::Mismatch);
        }
        if self.conversion_integrity(segment)? {
            Ok(ConversionRead::Verified(file_digest))
        } else {
            Ok(ConversionRead::Mismatch)
        }
    }

    /// The P3 size of the file fold before set union, including rejected
    /// entries of folded frames. An item capacity refusal withholds the fold.
    #[must_use]
    pub const fn labelling_size(&self) -> Option<u128> {
        self.labelling_size
    }

    #[cfg(test)]
    pub(in crate::v2) fn single_dictionary_candidates(
        reservation: &super::TermReservation<'_>,
        decoded: &super::DecodedTerms<'_>,
    ) -> u128 {
        let mut size = LabellingSize::default();
        size.terms(reservation, decoded).unwrap();
        size.size(0)
    }

    /// The canonical and labelling report collected with the read's limits.
    #[must_use]
    pub fn read_labelling(&self) -> Option<&ReadContentLabelling> {
        self.read_labelling.as_deref()
    }

    /// Take the resolved RDF fold of a registry 3 file when the read omitted no content.
    ///
    /// Use this at dataset-only boundaries that cannot return the read
    /// evidence. A false index or commit claim over readable content and a
    /// complete uncommitted suffix do not prevent projection.
    ///
    /// # Errors
    /// Returns the registry mismatch or the cause of the omission, width
    /// refusal, item refusal, recovery or trailing damage.
    pub fn into_complete_rdf(self) -> Result<RdfFold, ReadError> {
        let mut complete = self.require_complete_content()?;
        complete.retain_visible_rdf();
        Ok(complete.rdf)
    }

    fn retain_visible_rdf(&mut self) {
        if !self.references.suppressions.is_empty() {
            self.rdf
                .retain_visible_lines(|line| !self.references.visible.hides_line(line));
        }
    }

    pub(super) fn require_complete_content(self) -> Result<Self, ReadError> {
        let graph = self.require_outer_content()?;
        graph.require_current_registry()?;
        Ok(graph)
    }

    // Private delivery must authorize the member before following Bundle links.
    pub(super) fn require_outer_content(mut self) -> Result<Self, ReadError> {
        if let Some(offset) = self.first_incomplete_blob {
            self.note_content_omission(offset);
        }
        self.require_materialized()
    }

    fn note_content_omission(&mut self, offset: usize) {
        self.first_content_omission = Some(
            self.first_content_omission
                .map_or(offset, |earlier| earlier.min(offset)),
        );
    }

    fn retain_content_failure(
        &mut self,
        offset: usize,
        failure: ReadFailure,
    ) -> Result<(), std::collections::TryReserveError> {
        self.record_fold_failure(offset, &failure);
        match &failure {
            ReadFailure::Content(error) => self.record_content_error(offset, error)?,
            ReadFailure::Wire(error) if error.reason != MalformedReason::CodecConstraint => {
                self.record_content_finding(offset, FrameRecordFinding::Malformed(error.reason))?;
            }
            _ => {}
        }
        self.note_content_omission(offset);
        super::fields::push(&mut self.frame_failures, ReadError { offset, failure })
    }
}

impl<'a> RdfGraph<'a> {
    pub(in crate::v2) fn own_segments(&self) -> impl ExactSizeIterator<Item = &OwnSegment<'a>> {
        self.own_segments.iter()
    }
}

/// Decode a GTS file into the graph model of its opening generation.
///
/// The first generation uses the existing reader over the original bytes.
/// The generation 2 graph projection checks framing, links, payloads, commits
/// and RDF positions. Frames with damaged payloads and rows held by unreadable
/// definitions stay outside the fold and carry findings. Complete opaque items
/// put subsequent term resolution in doubt. An item that requires unsupported
/// content interpretation prevents a complete graph projection.
/// An unreadable opener or unavailable link hash leaves its segment's items
/// delimited and counted until the next opener.
/// Reaching the item limit after opening a segment preserves the checks on
/// the prefix and leaves the file fold empty.
/// The reader can recover at a verified resync opener after failure of the
/// framing test or opening generation recognition. A verified parity frame
/// can resume a readable segment after undelimitable bytes. Broken frames
/// retain their original link findings even when the reader recovers.
/// If the final segment ends inside or outside the item grammar, the reader
/// returns the checked prefix and the extent of the trailing bytes.
/// A recovery candidate refused by the total decoded-byte budget is reported
/// with its input location. Later complete frames retain their wire checks.
/// Parity findings describe the supplied bytes before any repair.
/// Indexes report comparisons against the observed prefix and never supply
/// graph content.
/// Signatures are checked with empty held-key and trust sets.
///
/// # Errors
/// Returns the byte position and reason when a graph cannot be produced.
pub fn read(bytes: &[u8], capacity: ReadCapacity) -> Result<ReadGraph<'_>, ReadError> {
    read_with_signature_inputs(bytes, capacity, &SignatureInputs::default())
}

/// Read a GTS file using caller-held keys and caller trust for generation 2.
///
/// Signature results use the final effective identifier of each retained
/// frame. The generation 1 result is produced by its original reader.
/// Use [`read_with_limits_and_signature_inputs`] for finite detection and
/// item nesting limits.
/// # Errors
/// Returns the byte position and reason when a graph cannot be produced.
pub fn read_with_signature_inputs<'a>(
    bytes: &'a [u8],
    capacity: ReadCapacity,
    signatures: &SignatureInputs<'_>,
) -> Result<ReadGraph<'a>, ReadError> {
    let limits = ReadLimits {
        second_generation: capacity,
        ..ReadLimits::default()
    };
    let mut evidence = InitialReadEvidence::default();
    let mut graph_limits = limits;
    charge_key_inputs(&mut graph_limits, signatures, None, &mut evidence)?;
    let credit = graph_limits.work.cryptographic_units;
    require_next_item(bytes, capacity)?;
    let opener = match delimit_bounded_opener(bytes) {
        Ok(Some(item)) => item,
        Ok(None) => {
            return Err(ReadError {
                offset: 0,
                failure: ReadFailure::Empty,
            });
        }
        Err(error) => {
            if !matches!(error.failure, ReadFailure::Framing(_)) {
                return Err(error);
            }
            let mut result = GraphReader::new(
                bytes,
                capacity,
                None,
                Some(super::NESTING_LIMIT),
                signatures,
            )
            .with_cryptographic_credit(credit)
            .recover_initial(error, None, &mut evidence)
            .map(ReadGraph::Second)?;
            if let ReadGraph::Second(graph) = &mut result {
                graph.whole_read_charge.cryptographic_units += evidence.key_input_spent;
            }
            let result = label_and_evaluate_profiles(result, limits, signatures, bytes.len())?;
            return evaluate_bundle(result, limits, signatures, None);
        }
    };
    let generation = opener.generation().map_err(|error| ReadError {
        offset: 0,
        failure: ReadFailure::Framing(error),
    })?;
    let result = match generation {
        Generation::First => Ok(ReadGraph::First(crate::reader::read(bytes, true, None))),
        Generation::Second | Generation::Unrecognized => GraphReader::new(
            bytes,
            capacity,
            None,
            Some(super::NESTING_LIMIT),
            signatures,
        )
        .with_cryptographic_credit(credit)
        .read_first(opener, generation, &mut evidence)
        .map(ReadGraph::Second),
        generation => Err(ReadError {
            offset: 0,
            failure: ReadFailure::Generation(generation),
        }),
    }?;
    let mut result = result;
    if let ReadGraph::Second(graph) = &mut result {
        graph.whole_read_charge.cryptographic_units += evidence.key_input_spent;
    }
    let result = label_and_evaluate_profiles(result, limits, signatures, bytes.len())?;
    evaluate_bundle(result, limits, signatures, None)
}

/// Decode a GTS file under one finite generation-neutral read contract.
///
/// Use this entry point for untrusted input. [`ReadLimits::default`] bounds
/// generation detection and both generation readers; callers handling larger
/// admitted datasets can raise the applicable finite fields.
///
/// # Errors
/// Returns the byte position and reason when a graph cannot be produced.
pub fn read_with_limits(bytes: &[u8], limits: ReadLimits) -> Result<ReadGraph<'_>, ReadError> {
    read_with_limits_and_signature_inputs(bytes, limits, &SignatureInputs::default())
}

/// Decode a GTS file with finite read limits and caller-supplied signature inputs.
///
/// # Errors
/// Returns the byte position and reason when a graph cannot be produced.
pub fn read_with_limits_and_signature_inputs<'a>(
    bytes: &'a [u8],
    limits: ReadLimits,
    signatures: &SignatureInputs<'_>,
) -> Result<ReadGraph<'a>, ReadError> {
    read_with_inputs(bytes, limits, signatures, None)
}

/// Read under finite capacities using the caller's signatures and validated P8 keys.
/// The same keys are used when a named graph state is reopened.
/// # Errors
/// Returns the first fatal framing, capacity or fold failure.
pub fn read_with_inputs<'a>(
    bytes: &'a [u8],
    limits: ReadLimits,
    signatures: &SignatureInputs<'_>,
    sealing: Option<&'a super::sealing::SealingInputs>,
) -> Result<ReadGraph<'a>, ReadError> {
    read_with_observations(
        bytes,
        limits,
        signatures,
        sealing,
        InitialReadEvidence::default(),
    )
}

fn read_with_observations<'a>(
    bytes: &'a [u8],
    limits: ReadLimits,
    signatures: &SignatureInputs<'_>,
    sealing: Option<&'a super::sealing::SealingInputs>,
    evidence: InitialReadEvidence<'a>,
) -> Result<ReadGraph<'a>, ReadError> {
    let result = bundle::own_folds(bytes, limits, signatures, sealing, evidence)?;
    evaluate_bundle(result, limits, signatures, sealing)
}

fn evaluate_bundle<'a>(
    mut result: ReadGraph<'a>,
    mut limits: ReadLimits,
    signatures: &SignatureInputs<'_>,
    sealing: Option<&'a super::sealing::SealingInputs>,
) -> Result<ReadGraph<'a>, ReadError> {
    if let ReadGraph::Second(graph) = &mut result {
        graph.nested_bundle_reads = bundle::evaluate(
            graph,
            &mut limits,
            signatures,
            sealing,
            report_header::ReaderClaim::FirstAndSecond,
        )?;
    }
    Ok(result)
}

#[derive(Clone, Copy, Default)]
enum SelectionCapture {
    #[default]
    None,
    Registry,
    SummaryRows,
    Substrings,
    SourceIndexes(binding_sources::SourceFamilies),
    StatementRows,
    FoldQuery,
}

#[derive(Default)]
struct InitialReadEvidence<'a> {
    selection: SelectionCapture,
    first_item_bytes: Option<usize>,
    recovery: Option<(FileFinding, CandidateRefusal)>,
    source_failure: Option<SourceReadFailure>,
    readers: report_header::ReaderClaim,
    append_extension: Option<&'a [u8]>,
    closing_read: orphan::ClosingRead,
    nested: bool,
    unopened_charge: WholeReadCharge,
    /// The cryptographic credit spent by the key-input schedule, which is
    /// debited before the first byte of the file is read.
    key_input_spent: u64,
}

fn whole_file_outcome<'a, 'keys>(
    bytes: &'a [u8],
    limits: ReadLimits,
    signatures: &'keys SignatureInputs<'keys>,
    sealing: Option<&'a super::sealing::SealingInputs>,
    source_failure: Option<SourceReadFailure>,
    readers: report_header::ReaderClaim,
) -> Result<WholeFileRead<'a, 'keys>, ReadError> {
    let result = shallow_file_outcome(
        bytes,
        limits,
        signatures,
        sealing,
        source_failure,
        readers,
        false,
    )?;
    complete_whole_file(result, limits, signatures, sealing, readers)
}

fn complete_whole_file<'a, 'keys>(
    mut result: WholeFileRead<'a, 'keys>,
    mut limits: ReadLimits,
    signatures: &'keys SignatureInputs<'keys>,
    sealing: Option<&'a super::sealing::SealingInputs>,
    readers: report_header::ReaderClaim,
) -> Result<WholeFileRead<'a, 'keys>, ReadError> {
    if let WholeFileRead::Opened(file) = &mut result
        && let ReadGraph::Second(graph) = &mut file.graph
    {
        graph.nested_bundle_reads =
            bundle::evaluate(graph, &mut limits, signatures, sealing, readers)?;
    }
    Ok(result)
}

fn shallow_file_outcome<'a, 'keys>(
    bytes: &'a [u8],
    limits: ReadLimits,
    signatures: &'keys SignatureInputs<'keys>,
    sealing: Option<&'a super::sealing::SealingInputs>,
    source_failure: Option<SourceReadFailure>,
    readers: report_header::ReaderClaim,
    nested: bool,
) -> Result<WholeFileRead<'a, 'keys>, ReadError> {
    let evidence = InitialReadEvidence {
        source_failure,
        readers,
        nested,
        ..InitialReadEvidence::default()
    };
    file_outcome_with_evidence(bytes, limits, signatures, sealing, evidence, None)
}

pub(super) fn read_proof_file<'a, 'keys>(
    bytes: &'a [u8],
    limits: ReadLimits,
    signatures: &'keys SignatureInputs<'keys>,
    sealing: Option<&'a super::sealing::SealingInputs>,
    proof: &mut super::proof::file::Observations,
) -> Result<WholeFileRead<'a, 'keys>, ReadError> {
    let result = file_outcome_with_evidence(
        bytes,
        limits,
        signatures,
        sealing,
        InitialReadEvidence {
            readers: report_header::ReaderClaim::SecondOnly,
            ..InitialReadEvidence::default()
        },
        Some(proof),
    )?;
    complete_whole_file(
        result,
        limits,
        signatures,
        sealing,
        report_header::ReaderClaim::SecondOnly,
    )
}

/// The caller key-input schedule of the cryptographic credit, which precedes
/// every byte of a file read under any entry point. Its entry is a stage
/// boundary of its tag. The credit the file stages may use is what is left in
/// `limits`, and the units spent are recorded in `evidence` for the charge of
/// the read.
///
/// # Errors
/// The stop of a failed debit or of an observed signal, at offset zero.
fn charge_key_inputs(
    limits: &mut ReadLimits,
    signatures: &SignatureInputs<'_>,
    sealing: Option<&super::sealing::SealingInputs>,
    evidence: &mut InitialReadEvidence<'_>,
) -> Result<(), ReadError> {
    let stopped = |stop| ReadError {
        offset: 0,
        failure: ReadFailure::Stopped(stop),
    };
    let mut cryptographic = Credit::new(limits.work.cryptographic_units, signatures.stop());
    cryptographic
        .debit_key_inputs(signatures, sealing)
        .map_err(stopped)?;
    evidence.key_input_spent = limits.work.cryptographic_units - cryptographic.remaining();
    limits.work.cryptographic_units = cryptographic.remaining();
    Ok(())
}

fn file_outcome_with_evidence<'a, 'keys>(
    bytes: &'a [u8],
    mut limits: ReadLimits,
    signatures: &'keys SignatureInputs<'keys>,
    sealing: Option<&'a super::sealing::SealingInputs>,
    mut evidence: InitialReadEvidence<'a>,
    proof: Option<&mut super::proof::file::Observations>,
) -> Result<WholeFileRead<'a, 'keys>, ReadError> {
    let source_failure = evidence.source_failure;
    let readers = evidence.readers;
    // The capacity states the credits before the key input schedule: for a
    // nested read, the remaining values at its entry.
    let work = limits.work;
    charge_key_inputs(&mut limits, signatures, sealing, &mut evidence)?;
    let labelling = *limits
        .labelling
        .get_or_insert_with(ReadLabellingLimits::default);
    let header = report_header::ReportHeader {
        readers,
        read: limits.second_generation,
        marks: signatures.marks.copied(),
        labelling,
        work,
        signatures,
    };
    match read_and_label(bytes, limits, signatures, sealing, &mut evidence, proof) {
        Ok(graph) => Ok(WholeFileRead::Opened(OpenedFile {
            graph,
            header,
            key_input_spent: evidence.key_input_spent,
        })),
        Err(error) => {
            let (finding, recovery) = if let Some((finding, refused)) = evidence.recovery {
                (
                    finding,
                    Some(FileFinding::RecoveryCapacity {
                        offset: refused.offset,
                        length: refused.length,
                        requested_total: refused.requested_total,
                    }),
                )
            } else {
                (
                    unopened_finding(&error, bytes.len(), evidence.first_item_bytes)
                        .ok_or(error)?,
                    None,
                )
            };
            let (finding, earlier_damage) = match (source_failure, finding) {
                (
                    Some(failure),
                    FileFinding::Damage(earlier @ FramingDamage::Undelimitable { .. }),
                ) => (FileFinding::ReadFailed(failure), Some(earlier)),
                (
                    Some(failure),
                    FileFinding::EmptyInput | FileFinding::Damage(FramingDamage::TornTail { .. }),
                ) => (FileFinding::ReadFailed(failure), None),
                (_, finding) => (finding, None),
            };
            Ok(WholeFileRead::Unopened(UnopenedFile {
                finding,
                earlier_damage,
                recovery,
                header,
                charge: WholeReadCharge {
                    cryptographic_units: evidence.key_input_spent,
                    ..evidence.unopened_charge
                },
            }))
        }
    }
}

fn read_and_label<'a>(
    bytes: &'a [u8],
    limits: ReadLimits,
    signatures: &SignatureInputs<'_>,
    sealing: Option<&'a super::sealing::SealingInputs>,
    evidence: &mut InitialReadEvidence<'a>,
    proof: Option<&mut super::proof::file::Observations>,
) -> Result<ReadGraph<'a>, ReadError> {
    let result = read_whole_graph(bytes, limits, signatures, sealing, evidence, proof)?;
    let extra = match &result {
        // This private append read observed a prefix whose closing witness
        // changes after filler. Its fold is not delivered. The appender
        // resolves the changed wire verdict before using any lineage.
        ReadGraph::Second(graph) if graph.append_tail.changed_healing_witness => return Ok(result),
        ReadGraph::Second(graph) => graph
            .append_tail
            .filled
            .as_ref()
            .map_or(0, |tail| tail.filler),
        ReadGraph::First(_) => 0,
    };
    let input_length = bytes.len() + extra;
    let mut result = label_and_evaluate_profiles(result, limits, signatures, input_length)?;
    if let ReadGraph::Second(graph) = &mut result {
        graph.whole_read_charge.cryptographic_units += evidence.key_input_spent;
    }
    Ok(result)
}

fn label_and_evaluate_profiles<'a>(
    mut result: ReadGraph<'a>,
    limits: ReadLimits,
    signatures: &SignatureInputs<'_>,
    input_length: usize,
) -> Result<ReadGraph<'a>, ReadError> {
    if let ReadGraph::Second(graph) = &mut result {
        graph.whole_read_limits = limits;
    }
    let stop = signatures.stop();
    let labelling = limits.labelling.or_else(|| {
        matches!(&result, ReadGraph::Second(graph) if bundle::reporting_segment(graph).is_some())
            .then(ReadLabellingLimits::default)
    });
    let credit = limits.work.labelling_units;
    let stopped = |stop| ReadError {
        offset: input_length,
        failure: ReadFailure::Stopped(stop),
    };
    // The stage boundary that precedes the labelling of the own folds.
    if matches!(result, ReadGraph::Second(_)) {
        observe(stop, Some(StageTag::OwnFoldLabelling)).map_err(stopped)?;
    }
    if let (Some(fold_limits), ReadGraph::Second(graph)) = (labelling, &mut result) {
        let mut capacity =
            LabellingCapacity::new(fold_limits.lines_per_fold, fold_limits.bytes_per_read)
                .with_credit(credit, stop);
        let report = graph
            .label_read_with_marks(
                Limit::new(u64::MAX),
                &mut capacity,
                signatures.marks.copied(),
            )
            .map_err(|cause| {
                let offset = match &cause {
                    ReadLabellingError::Segment(error) => error.offset,
                    _ => input_length,
                };
                if let ReadLabellingError::Stopped(stop) = &cause {
                    return ReadError {
                        offset,
                        failure: ReadFailure::Stopped(*stop),
                    };
                }
                let failure = match try_boxed(cause) {
                    Ok(cause) => ReadFailure::Labelling(cause),
                    Err(error) => error.into(),
                };
                ReadError { offset, failure }
            })?;
        graph.read_labelling = Some(try_boxed(report).map_err(|error| ReadError {
            offset: input_length,
            failure: error.into(),
        })?);
        graph.whole_read_charge.labelled = capacity.total();
        graph.whole_read_charge.labelling_units =
            credit - capacity.remaining_credit().unwrap_or(credit);
    }
    let result = evaluate_profiles(result, input_length)?;
    // The last stage boundary: a signal raised after the final debit still
    // ends the read.
    if matches!(result, ReadGraph::Second(_)) {
        observe(stop, None).map_err(stopped)?;
    }
    Ok(result)
}

fn evaluate_profiles(mut result: ReadGraph<'_>, offset: usize) -> Result<ReadGraph<'_>, ReadError> {
    if let ReadGraph::Second(graph) = &mut result {
        super::profile::evaluate_whole(graph, offset)?;
    }
    Ok(result)
}

/// Identify the opening generation under the caller's detection ceilings.
///
/// This delimits only the first item. It does not materialize either generation's
/// graph or apply a generation-specific read contract.
///
/// # Errors
/// Returns the typed detection refusal when the opener exceeds its byte, depth or
/// work ceiling, or when its CBOR framing is malformed.
pub fn detect_generation_with_capacity(
    bytes: &[u8],
    capacity: DetectionCapacity,
) -> Result<Option<Generation>, ReadError> {
    let mut work = 0;
    detect_opener(bytes, capacity, &mut work)
        .map(|detected| detected.map(|(_opener, generation)| generation))
}

fn read_whole_graph<'a>(
    bytes: &'a [u8],
    limits: ReadLimits,
    signatures: &SignatureInputs<'_>,
    sealing: Option<&'a super::sealing::SealingInputs>,
    evidence: &mut InitialReadEvidence<'a>,
    proof: Option<&mut super::proof::file::Observations>,
) -> Result<ReadGraph<'a>, ReadError> {
    let capacity = limits.second_generation;
    // A nested read shares its P7 allowance even if its opener delegates
    // to generation 1. A top-level legacy read keeps its own limits.
    if evidence.nested {
        require_next_item(bytes, capacity)?;
    }
    let mut detection_work = 0;
    let (opener, generation) = match detect_opener(bytes, limits.detection, &mut detection_work) {
        Ok(Some(detected)) => detected,
        Ok(None) => {
            return Err(ReadError {
                offset: 0,
                failure: ReadFailure::Empty,
            });
        }
        Err(error) => {
            if !matches!(error.failure, ReadFailure::Framing(_)) {
                return Err(error);
            }
            require_next_item(bytes, capacity)?;
            return GraphReader::new(
                bytes,
                capacity,
                Some((limits.detection, detection_work)),
                Some(
                    limits
                        .second_generation_nesting_depth
                        .min(super::NESTING_LIMIT),
                ),
                signatures,
            )
            .with_cryptographic_credit(limits.work.cryptographic_units)
            .with_sealing(sealing)
            .with_source_failure(evidence.source_failure)
            .with_proof_observation(proof)
            .with_append_extension(evidence.append_extension)
            .with_closing_read(evidence.closing_read)
            .with_profiles(evidence.readers)
            .with_selection(evidence.selection)?
            .recover_initial(error, None, evidence)
            .map(ReadGraph::Second);
        }
    };
    evidence.first_item_bytes = Some(opener.bytes().len());
    match generation {
        Generation::First if !evidence.readers.reads_first() => {
            evidence.unopened_charge.items = 1;
            Err(ReadError {
                offset: 0,
                failure: ReadFailure::Generation(Generation::Unsupported(1)),
            })
        }
        Generation::First if evidence.source_failure.is_some() => Err(ReadError {
            offset: 0,
            failure: ReadFailure::Generation(generation),
        }),
        Generation::First => crate::reader::read_with_limits(
            bytes,
            crate::reader::ReadOptions::new(true, None),
            limits.first_generation,
        )
        .map(ReadGraph::First)
        .map_err(|error| ReadError {
            offset: 0,
            failure: ReadFailure::FirstGenerationCapacity(error),
        }),
        Generation::Second | Generation::Unrecognized => {
            require_next_item(bytes, capacity)?;
            GraphReader::new(
                bytes,
                capacity,
                Some((limits.detection, detection_work)),
                Some(
                    limits
                        .second_generation_nesting_depth
                        .min(super::NESTING_LIMIT),
                ),
                signatures,
            )
            .with_cryptographic_credit(limits.work.cryptographic_units)
            .with_sealing(sealing)
            .with_source_failure(evidence.source_failure)
            .with_proof_observation(proof)
            .with_append_extension(evidence.append_extension)
            .with_closing_read(evidence.closing_read)
            .with_profiles(evidence.readers)
            .with_selection(evidence.selection)?
            .read_first(opener, generation, evidence)
            .map(ReadGraph::Second)
        }
        generation => {
            evidence.unopened_charge.items = 1;
            Err(ReadError {
                offset: 0,
                failure: ReadFailure::Generation(generation),
            })
        }
    }
}

fn require_next_item(bytes: &[u8], capacity: ReadCapacity) -> Result<(), ReadError> {
    if capacity.items == 0 && !bytes.is_empty() {
        return Err(ReadError {
            offset: 0,
            failure: ReadFailure::ItemCapacity {
                limit: 0,
                boundary: 0,
                length: bytes.len(),
            },
        });
    }
    Ok(())
}

fn detect_opener<'a>(
    bytes: &'a [u8],
    capacity: DetectionCapacity,
    work_used: &mut usize,
) -> Result<Option<(Item<'a>, Generation)>, ReadError> {
    let encoded_limit = capacity.encoded_opener_bytes.min(capacity.work);
    let available = bytes.len().min(encoded_limit);
    let refusal = |required_bytes: usize| {
        let failure = if capacity.encoded_opener_bytes <= capacity.work {
            ReadFailure::DetectionBytes {
                required: required_bytes,
                limit: capacity.encoded_opener_bytes,
                cause: None,
            }
        } else {
            ReadFailure::DetectionWork {
                required: required_bytes,
                limit: capacity.work,
                cause: None,
            }
        };
        ReadError { offset: 0, failure }
    };
    if available == 0 && !bytes.is_empty() {
        return Err(refusal(1));
    }
    match Item::first_with_depth(
        &bytes[..available],
        capacity.nesting_depth.min(super::NESTING_LIMIT),
    ) {
        Ok(Some(item)) => {
            let required = item
                .bytes()
                .len()
                .saturating_mul(DetectionCapacity::OPENER_WORK_PER_BYTE);
            if required > capacity.work {
                return Err(ReadError {
                    offset: 0,
                    failure: ReadFailure::DetectionWork {
                        required,
                        limit: capacity.work,
                        cause: None,
                    },
                });
            }
            *work_used = required;
            let generation = item.generation().map_err(|error| ReadError {
                offset: 0,
                failure: ReadFailure::Framing(error),
            })?;
            Ok(Some((item, generation)))
        }
        Ok(None) => Ok(None),
        Err(error)
            if matches!(error.kind(), DecodeErrorKind::Truncated) && bytes.len() > available =>
        {
            Err(refusal(available.saturating_add(1)))
        }
        Err(error) => {
            *work_used = usize::try_from(error.offset())
                .unwrap_or(usize::MAX)
                .saturating_add(1)
                .min(available);
            match error.kind() {
                DecodeErrorKind::Depth { limit } => Err(ReadError {
                    offset: usize::try_from(error.offset()).unwrap_or(usize::MAX),
                    failure: ReadFailure::DetectionDepth {
                        required: limit.saturating_add(1),
                        limit,
                        cause: error,
                    },
                }),
                _ => Err(ReadError {
                    offset: 0,
                    failure: ReadFailure::Framing(error),
                }),
            }
        }
    }
}

/// Delimit the first item under the format's nesting limit, refusing a deeper
/// one with the same depth refusal and offset as the bounded reader.
fn delimit_bounded_opener(bytes: &[u8]) -> Result<Option<Item<'_>>, ReadError> {
    Item::first_with_depth(bytes, super::NESTING_LIMIT).map_err(|error| match error.kind() {
        DecodeErrorKind::Depth { limit } => ReadError {
            offset: usize::try_from(error.offset()).unwrap_or(usize::MAX),
            failure: ReadFailure::DetectionDepth {
                required: limit.saturating_add(1),
                limit,
                cause: error,
            },
        },
        _ => ReadError {
            offset: 0,
            failure: ReadFailure::Framing(error),
        },
    })
}

fn delimit(bytes: &[u8], offset: usize) -> Result<Option<Item<'_>>, ReadError> {
    Item::first(&bytes[offset..]).map_err(|error| ReadError {
        offset,
        failure: ReadFailure::Framing(error),
    })
}

fn framing_damage(error: &ReadError, end: usize) -> Option<FramingDamage> {
    let ReadFailure::Framing(cause) = &error.failure else {
        return None;
    };
    let offset = error.offset;
    let length = end - offset;
    match cause.kind() {
        DecodeErrorKind::Truncated => Some(FramingDamage::TornTail { offset, length }),
        DecodeErrorKind::Malformed(_) => Some(FramingDamage::Undelimitable { offset, length }),
        _ => None,
    }
}

struct PendingKeyTable {
    offset: usize,
    wire: usize,
    key: super::sealing::PendingKey<'static>,
}

struct Segment<'a> {
    seal_layout: sealing::ClearIndexes,
    keys: super::sealing::KeyTable<'static>,
    members: super::sealing::MemberHistory,
    opening_pack: Option<u64>,
    pending_keys: Option<PendingKeyTable>,
    registry: NonZeroU64,
    canonical_claim: bool,
    verifier: SegmentVerifier,
    dictionary: SegmentDictionary,
    ordinal: Option<u64>,
    file_ordinal: u64,
    header_identifier: [u8; DIGEST_LENGTH],
    authentication: AuthenticationProgress,
    durability: SegmentDurability,
    end: FileEnd,
    units: FastMap<[u8; 32], Unit<'a>>,
    sealed_only_units: crate::FastSet<[u8; 32]>,
    refused_state_recipes: Vec<blob::RefusedStateRecipe>,
    unit_usage: UnitUsage,
    parity: ParityStream<'a>,
    stream_cadence: Option<super::profile::Cadence>,
    index_storage: StorageIndex,
    snapshot: super::snapshot::ObservedClose,
    index_content: IndexContent,
    summaries: super::summary::Intervals,
    summary_store: super::summary::Store<'static>,
    pending_rows: Vec<PendingRows>,
    references: PendingReferences,
    labelling: LabellingSize,
    state_run: Option<RunStart>,
    direct: DirectPayloads<'a>,
}

enum Unit<'a> {
    Blob(usize),
    Chunk(Cow<'a, [u8]>),
    ObservedChunk(usize),
}

struct GraphFrame<'a> {
    offset: usize,
    witness_bytes: usize,
    // A held commit can be delivered after a rejected successor's payload check.
    decoded_through: u64,
    /// The items the read had counted through this frame, not those it had
    /// already counted ahead of it.
    items_through: u64,
    envelope: FrameEnvelope<'a>,
    checked: FrameCheck<'a>,
}

impl GraphFrame<'_> {
    const fn healing(&self) -> bool {
        matches!(self.checked.link.state, LinkState::Healed)
    }
}

struct FailedItem<'a> {
    failure: ReadFailure,
    retained_frame: Option<GraphFrame<'a>>,
    storage_item: Option<IndexStorageItem>,
    opener: bool,
}

impl From<ResyncRefusal> for CandidateRefusal {
    fn from(refused: ResyncRefusal) -> Self {
        Self {
            offset: refused.offset,
            length: RESYNC_MAX_BYTES,
            requested_total: refused.requested_total,
        }
    }
}

struct PendingRows {
    origin: RowOrigin,
    scope: RowScope,
    rows: Vec<Row>,
}

#[derive(Clone, Copy)]
struct RowOrigin {
    offset: usize,
    segment: u64,
    position: u64,
    sealed: bool,
}

enum Recovery<'a> {
    Resync(ResyncCandidate<'a>),
    Parity {
        offset: usize,
        region_counted: bool,
        candidate: ParityResumption<'a>,
    },
}

pub(super) enum RecoveryFailure {
    Capacity(CandidateRefusal),
    Depth(RecoveryDepth),
}

pub(super) struct RecoveryDepth {
    pub(super) offset: usize,
    pub(super) limit: usize,
    pub(super) cause: StructuralError,
    pub(super) detection: bool,
}

#[derive(Default)]
struct HeldItems<'a> {
    complete: VecDeque<Item<'a>>,
    complete_end: usize,
    next: Option<Result<Option<Item<'a>>, ReadError>>,
    region_counted: bool,
}

impl<'a> HeldItems<'a> {
    fn peek(&mut self, reader: &GraphReader<'a, '_>, offset: usize) -> Option<Item<'a>> {
        if let Some(item) = self.complete.front() {
            return Some(*item);
        }
        if offset == reader.bytes.len()
            && let Some(witness) = reader.state_commit_witness
        {
            return Some(witness);
        }
        self.next
            .get_or_insert_with(|| reader.next_item(offset))
            .as_ref()
            .ok()
            .and_then(|item| *item)
    }

    fn take(
        &mut self,
        reader: &mut GraphReader<'a, '_>,
        offset: usize,
    ) -> Result<Option<Item<'a>>, ReadError> {
        if let Some(item) = self.complete.pop_front() {
            return Ok(Some(item));
        }
        let next = self
            .next
            .take()
            .unwrap_or_else(|| reader.next_item(offset))?;
        if next.is_some() {
            reader.count_item(offset)?;
        }
        Ok(next)
    }
}

struct GraphReader<'a, 'keys> {
    bytes: &'a [u8],
    append_extension: Option<&'a [u8]>,
    append_filled: Option<FilledAppendTail>,
    append_healing_witness: Option<usize>,
    closing_read: orphan::ClosingRead,
    source_failure: Option<SourceReadFailure>,
    scan: ResyncScan<'a>,
    initial_scan: Option<ResyncScan<'a>>,
    initial_end: Option<usize>,
    initial_refusal: Option<ReadError>,
    initial_exhausted: bool,
    initial_nesting_depth: Option<usize>,
    item_nesting_depth: Option<usize>,
    graph: RdfGraph<'a>,
    values: ValueStore,
    frame_owners: FrameOwners,
    reference_claims: ReferenceClaims,
    first_segment: u64,
    state_replay: bool,
    stop_after_segment: bool,
    state_commit_witness: Option<Item<'a>>,
    visibility: VisibilityProgress,
    skipped_registry: Option<NonZeroU64>,
    payload: PayloadBudget,
    past: PastChecks<'a>,
    formed: FormedBudget,
    items: u64,
    item_limit: u64,
    dictionary_parent_remaining: u64,
    rebuilt: RebuildBudget,
    blob_claims: Vec<BlobClaim<'a>>,
    labelling_size: u128,
    sealing: Option<&'a super::sealing::SealingInputs>,
    failures: super::sealing::OpeningCounts,
    signature_inputs: &'keys SignatureInputs<'keys>,
    /// The cryptographic credit left for the stages of the file, and what it
    /// was when the file began.
    cryptographic: Credit<'keys>,
    cryptographic_initial: u64,
    proof_observation: Option<&'keys mut super::proof::file::Observations>,
}

impl<'a, 'keys> GraphReader<'a, 'keys> {
    fn new(
        bytes: &'a [u8],
        capacity: ReadCapacity,
        detection: Option<(DetectionCapacity, usize)>,
        item_nesting_depth: Option<usize>,
        signature_inputs: &'keys SignatureInputs<'keys>,
    ) -> Self {
        let (initial_scan, initial_end, initial_refusal) =
            detection.map_or((None, None, None), |(detection, used)| {
                let remaining = detection.work.saturating_sub(used);
                let work_end = remaining / DetectionCapacity::RECOVERY_WORK_PER_BYTE;
                let byte_end = detection.encoded_opener_bytes;
                let end = bytes.len().min(work_end).min(byte_end);
                let refusal = (end < bytes.len()).then(|| {
                    let failure = if byte_end <= work_end {
                        ReadFailure::DetectionBytes {
                            required: end.saturating_add(1),
                            limit: byte_end,
                            cause: None,
                        }
                    } else {
                        ReadFailure::DetectionWork {
                            required: used.saturating_add(
                                end.saturating_add(1)
                                    .saturating_mul(DetectionCapacity::RECOVERY_WORK_PER_BYTE),
                            ),
                            limit: detection.work,
                            cause: None,
                        }
                    };
                    ReadError {
                        offset: end,
                        failure,
                    }
                });
                (
                    Some(ResyncScan::with_depth(
                        &bytes[..end],
                        detection.nesting_depth,
                    )),
                    Some(end),
                    refusal,
                )
            });
        let initial_nesting_depth = detection.map(|(capacity, _)| capacity.nesting_depth);
        let scan = item_nesting_depth.map_or_else(
            || ResyncScan::new(bytes),
            |depth| ResyncScan::with_depth(bytes, depth),
        );
        Self {
            bytes,
            append_extension: None,
            append_filled: None,
            append_healing_witness: None,
            closing_read: orphan::ClosingRead::Skip,
            source_failure: None,
            scan,
            initial_scan,
            initial_end,
            initial_refusal,
            initial_exhausted: false,
            initial_nesting_depth,
            item_nesting_depth,
            graph: RdfGraph {
                state_source: StateSource::new(bytes),
                profile_capabilities: super::WHOLE_PROFILE_CAPABILITIES,
                ..RdfGraph::default()
            },
            values: ValueStore::default(),
            frame_owners: FrameOwners::default(),
            reference_claims: ReferenceClaims::default(),
            first_segment: 0,
            state_replay: false,
            stop_after_segment: false,
            state_commit_witness: None,
            visibility: VisibilityProgress::default(),
            skipped_registry: None,
            payload: {
                let mut budget = PayloadBudget::new(capacity.payload);
                budget.marks = signature_inputs.marks.copied();
                budget
            },
            past: PastChecks::new(capacity.payload.decoded_bytes_per_read),
            formed: FormedBudget::new(capacity.formed_bytes),
            items: 0,
            item_limit: capacity.items,
            dictionary_parent_remaining: capacity.payload.decoded_bytes_per_read,
            rebuilt: RebuildBudget::new(capacity.rebuilt_bytes),
            blob_claims: Vec::new(),
            labelling_size: 0,
            sealing: None,
            failures: super::sealing::OpeningCounts::default(),
            cryptographic: Credit::whole(u64::MAX, signature_inputs),
            cryptographic_initial: u64::MAX,
            signature_inputs,
            proof_observation: None,
        }
    }

    /// Give the file the cryptographic credit its read has left.
    #[expect(
        clippy::result_large_err,
        reason = "preserve the native allocation cause without another allocation"
    )]
    fn with_selection(mut self, capture: SelectionCapture) -> Result<Self, ReadError> {
        if matches!(
            capture,
            SelectionCapture::Substrings | SelectionCapture::FoldQuery
        ) {
            self.graph.substrings = Some(try_boxed(substrings::Substrings::default()).map_err(
                |error| ReadError {
                    offset: 0,
                    failure: error.into(),
                },
            )?);
        }
        match capture {
            SelectionCapture::None | SelectionCapture::Substrings => {}
            SelectionCapture::Registry => self.payload.recovery_only(),
            SelectionCapture::SummaryRows => self.graph.summary_rows = Some(Vec::new()),
            SelectionCapture::SourceIndexes(family) => {
                self.graph.source_indexes = Some((family, Vec::new()));
            }
            SelectionCapture::StatementRows | SelectionCapture::FoldQuery => {
                let families = if matches!(capture, SelectionCapture::FoldQuery) {
                    self.graph.definition_frames = Some(
                        try_boxed(definition_query::DefinitionCapture::default()).map_err(
                            |cause| ReadError {
                                offset: 0,
                                failure: cause.into(),
                            },
                        )?,
                    );
                    self.reference_claims.origins = Some(
                        try_boxed(super::references::ReferenceOrigins::default()).map_err(
                            |error| ReadError {
                                offset: 0,
                                failure: error.into(),
                            },
                        )?,
                    );
                    binding_sources::SourceFamilies::All
                } else {
                    binding_sources::SourceFamilies::Statements
                };
                self.graph.source_indexes = Some((families, Vec::new()));
                self.graph.statement_rows = Some(statement_query::StatementRows::default());
            }
        }
        Ok(self)
    }

    fn with_cryptographic_credit(mut self, units: u64) -> Self {
        self.cryptographic = Credit::whole(units, self.signature_inputs);
        self.cryptographic_initial = units;
        self
    }

    fn with_sealing(mut self, sealing: Option<&'a super::sealing::SealingInputs>) -> Self {
        self.sealing = sealing;
        self
    }

    fn with_proof_observation(
        mut self,
        proof: Option<&'keys mut super::proof::file::Observations>,
    ) -> Self {
        self.proof_observation = proof;
        self
    }

    fn observe_proof_opener(
        &mut self,
        ordinal: u64,
        offset: usize,
        identifier: Option<[u8; DIGEST_LENGTH]>,
    ) -> Result<(), ReadError> {
        if let Some(proof) = &mut self.proof_observation {
            proof.open(ordinal, identifier).map_err(|cause| ReadError {
                offset,
                failure: cause.into(),
            })?;
        }
        Ok(())
    }

    fn with_append_extension(mut self, extended: Option<&'a [u8]>) -> Self {
        self.append_extension = extended;
        self
    }

    fn with_source_failure(mut self, failure: Option<SourceReadFailure>) -> Self {
        self.source_failure = failure;
        self
    }

    fn scan_end(&self) -> usize {
        self.initial_end.unwrap_or(self.bytes.len())
    }

    fn finish_detection(&mut self) {
        // A later failed item can overlap the dispatch scan (P1 §6.7).
        // Carry its cursor so the same occurrence is never charged twice.
        if let Some(scan) = self.initial_scan.take() {
            self.scan.restore_offset(scan.next_offset());
        }
        self.initial_end = None;
        self.initial_refusal = None;
        self.initial_exhausted = false;
        self.initial_nesting_depth = None;
    }

    fn detection_exhausted(&self) -> bool {
        self.initial_exhausted
    }

    fn detection_refusal(&mut self, initial: &ReadError) -> Option<ReadError> {
        if !self.detection_exhausted() {
            return None;
        }
        let mut refusal = self.initial_refusal.take()?;
        let ReadFailure::Framing(cause) = &initial.failure else {
            return Some(refusal);
        };
        match &mut refusal.failure {
            ReadFailure::DetectionBytes { cause: slot, .. }
            | ReadFailure::DetectionWork { cause: slot, .. } => {
                *slot = Some(cause.clone());
            }
            _ => {}
        }
        Some(refusal)
    }

    fn with_profiles(mut self, readers: report_header::ReaderClaim) -> Self {
        self.graph.profile_capabilities = readers.whole_profiles();
        self
    }

    fn read_first(
        mut self,
        opener: Item<'a>,
        generation: Generation,
        evidence: &mut InitialReadEvidence<'a>,
    ) -> Result<RdfGraph<'a>, ReadError> {
        let end = opener.bytes().len();
        let failure = if generation == Generation::Second {
            self.admit_body_nesting(opener.bytes(), 0)?;
            match decode_opener(opener) {
                Ok(header) => {
                    self.finish_detection();
                    return self.read_opened(header, 0, end);
                }
                Err(failure) => failure,
            }
        } else {
            ReadFailure::Generation(generation)
        };
        self.recover_initial(ReadError { offset: 0, failure }, Some(end), evidence)
    }

    fn recover_initial(
        mut self,
        initial: ReadError,
        framed_end: Option<usize>,
        evidence: &mut InitialReadEvidence<'a>,
    ) -> Result<RdfGraph<'a>, ReadError> {
        let mut items = HeldItems::default();
        let unreadable_opener =
            framed_end.filter(|_| matches!(initial.failure, ReadFailure::Wire(_)));
        let end = if let Some(end) = framed_end {
            self.count_item(0)?;
            // A foreign first item is a dispatch stop unless recovery accepts
            // an opener inside it. Its following items cannot affect that
            // decision. Only a malformed opener can need the held suffix.
            if !matches!(
                initial.failure,
                ReadFailure::Generation(Generation::Unrecognized)
            ) && let Err(error) = self.count_held_items(end, &mut items)
            {
                if let Some(opener_end) = unreadable_opener
                    && matches!(error.failure, ReadFailure::ItemCapacity { .. })
                {
                    return self.read_skipped_initial(initial, opener_end, items, None);
                }
                return Err(error);
            }
            end
        } else if self.count_undelimited(&initial, false)?.is_some() {
            self.scan_end()
        } else {
            return Err(initial);
        };
        let refusal = match self.scan_resync(0, end) {
            Ok(Some(candidate)) => {
                let start = candidate.offset;
                let end = start + candidate.bytes.len();
                self.admit_body_nesting(candidate.bytes, start)?;
                // Classify the rejected initial prefix under dispatch bounds.
                let segment = self.resume_segment(initial, &candidate, None)?;
                self.finish_detection();
                return self.read_segment(segment, start, end, HeldItems::default());
            }
            Ok(None) => None,
            Err(RecoveryFailure::Capacity(refused)) => Some(refused),
            Err(RecoveryFailure::Depth(depth)) => return Err(depth.into()),
        };
        if let Some(refusal) = self.detection_refusal(&initial) {
            return Err(refusal);
        }
        if let Some(opener_end) = unreadable_opener {
            return self.read_skipped_initial(initial, opener_end, items, refusal);
        }
        if let Some(refused) = refusal
            && let Some(finding) = unopened_finding(&initial, self.bytes.len(), framed_end)
        {
            evidence.recovery = Some((finding, refused));
        }
        evidence.unopened_charge = WholeReadCharge {
            items: self.items,
            decoded: self.payload.charged(),
            ..WholeReadCharge::default()
        };
        Err(refusal.map_or(initial, |refused| ReadError {
            offset: refused.offset,
            failure: ReadFailure::PayloadRefusal(PayloadRefusal::TotalDecoded(
                refused.requested_total,
            )),
        }))
    }

    fn read_skipped_initial(
        mut self,
        initial: ReadError,
        opener_end: usize,
        mut items: HeldItems<'a>,
        refusal: Option<CandidateRefusal>,
    ) -> Result<RdfGraph<'a>, ReadError> {
        self.finish_detection();
        let mut offset = opener_end;
        for item in &items.complete {
            self.admit_body_nesting(item.bytes(), offset)?;
            offset += item.bytes().len();
        }
        // The lookahead already charged an undelimitable region. Delimit it
        // under the body bounds without attempting to acquire another slot.
        items.next = items
            .region_counted
            .then(|| self.delimit_item(self.bytes.len(), offset));
        self.skip_segment(initial, None, opener_end)?;
        if let Some(refused) = refusal {
            self.observe_recovery_refusal(refused, opener_end, None);
        }
        self.read_segment(None, 0, opener_end, items)
    }

    fn count_undelimited(
        &mut self,
        failure: &ReadError,
        region_counted: bool,
    ) -> Result<Option<bool>, ReadError> {
        let ReadFailure::Framing(error) = &failure.failure else {
            return Ok(None);
        };
        let counted = match error.kind() {
            DecodeErrorKind::Malformed(_) => {
                if !region_counted {
                    self.count_item(failure.offset)?;
                }
                true
            }
            DecodeErrorKind::Truncated => region_counted,
            _ => return Ok(None),
        };
        Ok(Some(counted))
    }

    fn note_unchecked_recovery(&mut self, start: usize, end: usize) {
        if start < end {
            self.graph.recovery_unchecked = true;
            if let Some(proof) = &mut self.proof_observation {
                proof.recovery_unchecked = true;
            }
        }
    }

    fn scan_resync(
        &mut self,
        start: usize,
        end: usize,
    ) -> Result<Option<ResyncCandidate<'a>>, RecoveryFailure> {
        // A resync opener starts a new run. No such opener was admitted
        // inside the verified run, even when its prefix ends at the commit.
        if self.state_replay {
            return Ok(None);
        }
        if self.items == self.item_limit {
            self.note_unchecked_recovery(start, end);
            return Ok(None);
        }
        if self.payload.total_refused() {
            self.note_unchecked_recovery(start, end);
        }
        let initial_end = self.initial_end;
        let initial = self.initial_scan.is_some();
        let (scanned, depth_refusal) = if let Some(scan) = &mut self.initial_scan {
            let scanned = scan.scan(start..end, &mut self.payload);
            self.initial_exhausted = scanned.as_ref().is_ok_and(Option::is_none)
                && initial_end.is_some_and(|admitted| scan.next_offset() >= admitted);
            let depth_refusal = scan.take_depth_refusal();
            (scanned, depth_refusal)
        } else {
            let scanned = self.scan.scan(start..end, &mut self.payload);
            let depth_refusal = self.scan.take_depth_refusal();
            (scanned, depth_refusal)
        };
        match (scanned, depth_refusal) {
            (Ok(None), Some((candidate_offset, limit, error))) => {
                let error_offset = usize::try_from(error.offset()).unwrap_or(usize::MAX);
                Err(RecoveryFailure::Depth(RecoveryDepth {
                    offset: candidate_offset.saturating_add(error_offset),
                    limit,
                    cause: error,
                    detection: initial,
                }))
            }
            (Ok(candidate), _) => Ok(candidate),
            (Err(refused), _) => Err(RecoveryFailure::Capacity(refused.into())),
        }
    }

    fn scan_recovery(
        &mut self,
        failure: &ReadError,
        scan_start: usize,
        region_counted: bool,
        mut segment: Option<&mut Segment<'a>>,
        held: &mut Option<GraphFrame<'a>>,
    ) -> Result<Option<Recovery<'a>>, ReadError> {
        let Some(region_counted) = self.count_undelimited(failure, region_counted)? else {
            return Ok(None);
        };
        if self.items == self.item_limit || self.payload.total_refused() {
            self.note_unchecked_recovery(scan_start, self.bytes.len());
            return Ok(None);
        }
        let damaged_start = failure.offset;
        let prior = self.scan_resync(scan_start, damaged_start);
        // A parity search needs the preceding frame in its history. A
        // refusal inside that frame leaves it outside the readable prefix.
        if !matches!(&prior, Err(RecoveryFailure::Depth(d)) if d.offset < damaged_start)
            && let Some(current) = segment.as_deref_mut()
        {
            self.deliver_held(held.take(), current)?;
        }
        let segment = segment.as_deref();
        let search = match prior {
            Ok(None) => self.search_recovery(damaged_start, region_counted, segment),
            Ok(Some(candidate)) => Ok(Some(Recovery::Resync(candidate))),
            Err(error) => Err(error),
        };
        match search {
            Ok(candidate) => Ok(candidate),
            Err(RecoveryFailure::Capacity(refused)) => {
                self.observe_recovery_refusal(refused, damaged_start, segment);
                Ok(None)
            }
            Err(RecoveryFailure::Depth(depth)) => {
                let boundary = if depth.offset < damaged_start {
                    // An eligible preceding item is scanned from its second byte.
                    scan_start.saturating_sub(1)
                } else {
                    damaged_start
                };
                let error = depth.into();
                if self.stop_at_wire_depth(&error, boundary) {
                    Ok(None)
                } else {
                    Err(error)
                }
            }
        }
    }

    fn search_recovery(
        &mut self,
        damaged_start: usize,
        region_counted: bool,
        segment: Option<&Segment<'a>>,
    ) -> Result<Option<Recovery<'a>>, RecoveryFailure> {
        let parity_slots = if region_counted { 1 } else { 2 };
        let history = segment
            .filter(|_| self.item_limit - self.items >= parity_slots)
            .map(|segment| segment.verifier.parity_history());
        for offset in damaged_start..self.bytes.len() {
            // Both candidate types start with a deterministic 11-field array.
            let bytes = &self.bytes[offset..];
            if bytes.first() != Some(&0x8b) {
                continue;
            }
            if let Some(candidate) = self.scan_resync(offset, offset + 1)? {
                return Ok(Some(Recovery::Resync(candidate)));
            }
            if let Some(history) = &history
                && let Some(candidate) =
                    history.scan_at(bytes, offset, &mut self.payload, self.item_nesting_depth)?
            {
                return Ok(Some(Recovery::Parity {
                    offset,
                    region_counted,
                    candidate,
                }));
            }
        }
        Ok(None)
    }

    fn observe_recovery_refusal(
        &mut self,
        refused: CandidateRefusal,
        damaged_start: usize,
        segment: Option<&Segment<'a>>,
    ) {
        let (ordinal, items) = if let Some(segment) = segment {
            (segment.file_ordinal, segment.parity.item_count())
        } else {
            let segment = self
                .graph
                .skipped_segments
                .last()
                .expect("an unlinked walk begins by recording its skipped opener");
            (segment.ordinal, segment.items)
        };
        let position = items - usize::from(refused.offset < damaged_start);
        self.graph.recovery_refusal = Some(RecoveryRefusal {
            segment: ordinal,
            position,
            offset: refused.offset,
            length: refused.length,
            requested_total: refused.requested_total,
        });
    }

    fn resume_parity(
        &mut self,
        region: Range<usize>,
        region_counted: bool,
        candidate: ParityResumption<'a>,
        segment: &mut Segment<'a>,
    ) -> Result<(), ReadError> {
        let offset = region.end;
        if !region_counted {
            self.count_item(region.start)?;
        }
        self.count_item(offset)?;
        let damage = FramingDamage::Undelimitable {
            offset: region.start,
            length: region.len(),
        };
        self.graph.left_out += 1;
        let accept = || {
            segment.parity.opaque_extent(region)?;
            segment.dictionary.mark_doubt();
            segment.end.observe_uncommitted();
            let detached = segment
                .verifier
                .resume_parity(candidate.anchor, &candidate.table)?;
            // The scan selects the parity item and charges THE TOTAL before
            // the scope judges it. P7 §1.3 keeps its fold at not_content.
            let refusal = self
                .payload
                .admit_scope(
                    [
                        candidate.decoded_length,
                        candidate.content_length,
                        candidate.signatures_length,
                    ],
                    candidate.decoded_length,
                )
                .err();
            let payload = if let Some(reason) = refusal {
                super::fields::push(
                    &mut self.graph.frame_wire_findings,
                    FrameWireFindings {
                        segment: segment.file_ordinal,
                        position: segment.parity.item_count(),
                        malformed: None,
                        unknown_type: None,
                        payload: Some(super::forward::PayloadVerdict::Unchecked(reason)),
                    },
                )?;
                PayloadOutcome::Unchecked(PayloadUnchecked::ExceedsCapacity)
            } else {
                PayloadOutcome::Verified
            };

            self.retain_frame_wire(FrameWireResult {
                class: super::link::FrameClass::Transparent,
                closing_index: false,
                detached: false,
                malformed: false,
                critical: Some(false),
                segment: segment.file_ordinal,
                position: segment.parity.item_count(),
                offset,
                length: candidate.length,
                frame_type: Some(FrameType::Parity as u64),
                decoded_length: Some(candidate.decoded_length),
                content_length: candidate.content_length,
                payload_length: candidate.payload_length,
                signatures_length: candidate.signatures_length,
                profile: FrameProfileFacts {
                    valid_commit: false,
                    signatures_valid: true,
                    // A recovered parity frame verifies an uncompressed payload.
                    stored_payload_length: Some(candidate.decoded_length),
                },
                link: LinkState::Linked,
                payload,
                stored: None,
                fold: FrameFold::NotContent,
            })?;
            segment
                .parity
                .other_item(offset..offset + candidate.length)?;
            segment.parity.profile_parity(candidate.table.span());
            segment.parity.observe(
                offset,
                offset + candidate.payload_end,
                match refusal {
                    Some(reason) => ParityCheck::Unchecked(reason),
                    None => ParityCheck::Table {
                        table: candidate.table,
                        payload_damaged: false,
                    },
                },
            )?;
            super::fields::push(
                &mut self.graph.parity_recoveries,
                ParityRecovery {
                    damage,
                    offset,
                    detached,
                },
            )
        };
        accept().map_err(|error| ReadError {
            offset,
            failure: error.into(),
        })
    }

    fn resume_segment(
        &mut self,
        original: ReadError,
        candidate: &ResyncCandidate<'a>,
        previous: Option<&mut Segment<'a>>,
    ) -> Result<Option<Segment<'a>>, ReadError> {
        let offset = original.offset;
        let damage = if candidate.offset > offset {
            let Err(prefix) = self.delimit_item(candidate.offset, offset) else {
                return Err(original);
            };
            Some(framing_damage(&prefix, candidate.offset).ok_or(prefix)?)
        } else {
            None
        };
        let start = candidate.offset;
        let end = start + candidate.bytes.len();
        self.count_item(candidate.offset)?;
        self.graph.left_out += u64::from(damage.is_some());
        let mut previous = previous;
        if let Some(previous) = previous.as_deref_mut() {
            if let Some(FramingDamage::Undelimitable { offset, length }) = damage {
                previous
                    .parity
                    .opaque_extent(offset..offset + length)
                    .map_err(|error| ReadError {
                        offset,
                        failure: error.into(),
                    })?;
            }
            let preceding_end = match damage {
                Some(FramingDamage::TornTail { offset, .. }) => offset,
                _ => start,
            };
            self.finish_segment(previous, preceding_end, Some(offset))?;
            if self.stop_after_segment {
                return Ok(None);
            }
        } else if !self.graph.skipped_segments.is_empty()
            && matches!(damage, Some(FramingDamage::Undelimitable { .. }))
        {
            self.count_skipped_item();
        }
        let segment = self.open_segment(
            candidate.header,
            start..end,
            previous.as_deref(),
            ResyncReach::Scanned,
            self.items,
        )?;
        self.remember_own_segment(
            segment.as_ref(),
            candidate.header,
            start..end,
            ResyncReach::Scanned,
            &HeldItems::default(),
        )?;
        super::fields::push(
            &mut self.graph.resynchronizations,
            Resynchronization {
                offset: candidate.offset,
                damage,
            },
        )
        .map_err(|error| ReadError {
            offset: candidate.offset,
            failure: error.into(),
        })?;
        Ok(segment)
    }

    fn read_opened(
        mut self,
        opener: Header<'a>,
        start: usize,
        end: usize,
    ) -> Result<RdfGraph<'a>, ReadError> {
        self.count_item(start)?;
        let segment =
            self.open_segment(opener, start..end, None, ResyncReach::Walked, self.items)?;
        self.remember_own_segment(
            segment.as_ref(),
            opener,
            start..end,
            ResyncReach::Walked,
            &HeldItems::default(),
        )?;
        self.read_segment(segment, start, end, HeldItems::default())
    }

    fn open_segment(
        &mut self,
        header: Header<'a>,
        extent: Range<usize>,
        previous: Option<&Segment<'a>>,
        reach: ResyncReach,
        items_at_opener: u64,
    ) -> Result<Option<Segment<'a>>, ReadError> {
        let offset = extent.start;
        let scope = self.payload.begin_scope(header, &mut self.formed);
        self.rebuilt.begin_scope(scope);
        let registry = header.registry_version();
        let file_ordinal = self.next_segment_ordinal();
        if !self.stop_after_segment
            && let Some(declaration) = header.resync()
        {
            let past = self
                .past
                .admit(
                    self.graph.resync_openers.len(),
                    offset,
                    declaration,
                    header.identifier().is_some(),
                )
                .map_err(|error| ReadError {
                    offset,
                    failure: error.into(),
                })?;
            super::fields::push(
                &mut self.graph.resync_openers,
                ResyncOpener {
                    segment: file_ordinal,
                    offset,
                    declared_offset: declaration.offset,
                    reach,
                    past,
                    marks_ignored: declaration.marks_ignored,
                },
            )
            .map_err(|error| ReadError {
                offset,
                failure: error.into(),
            })?;
        }
        let checked_lineage = self.observe_lineage(header, offset, file_ordinal, previous)?;
        if registry.get() > super::REGISTRY_VERSION {
            super::fields::push(&mut self.graph.unsupported_registries, (offset, registry))
                .map_err(|error| ReadError {
                    offset,
                    failure: error.into(),
                })?;
        }
        let Some(identifier) = header.identifier() else {
            self.skip_segment(
                ReadError {
                    offset,
                    failure: ReadFailure::UnavailableHash(header.hash_algorithm()),
                },
                Some(header),
                extent.len(),
            )?;
            self.skipped_registry = Some(registry);
            return Ok(None);
        };
        self.observe_proof_opener(file_ordinal, offset, Some(identifier))?;
        let mut segment = segment_from_header(header, identifier, extent, file_ordinal)
            .map_err(|failure| ReadError { offset, failure })?;
        if self.stop_after_segment {
            self.graph.canonical_claim = segment.canonical_claim;
        } else if segment.canonical_claim {
            super::fields::push(&mut self.graph.claimed_segments, file_ordinal).map_err(
                |error| ReadError {
                    offset,
                    failure: error.into(),
                },
            )?;
        }
        segment.labelling.blob_start = self.blob_claims.len();
        segment.state_run = if header.resync().is_some() || header.lineage().is_none() {
            self.remember_state_start(file_ordinal, offset, items_at_opener)?;
            Some(self.run_start(file_ordinal, offset))
        } else if checked_lineage {
            previous.and_then(|segment| segment.state_run)
        } else {
            None
        };
        if !self.stop_after_segment
            && let Some(profile) = header.profile()
        {
            let enabled = self
                .graph
                .profile_capabilities
                .iter()
                .any(|capability| capability.profile as u64 == profile.get());
            if enabled && super::profile::is_stream(profile) {
                segment.stream_cadence = Some(super::profile::Cadence::default());
                segment.parity.stream_profile(file_ordinal);
            } else if enabled && let Some(profile) = super::profile::implemented_whole(profile) {
                super::fields::push(
                    &mut self.graph.profile_declarations,
                    super::profile::ProfileDeclaration {
                        segment: file_ordinal,
                        profile,
                        lineage_checked: checked_lineage,
                        canonical_claimed: if profile == super::Profile::Container {
                            header.canonical().is_some()
                        } else {
                            segment.canonical_claim
                        },
                    },
                )
                .map_err(|error| ReadError {
                    offset,
                    failure: error.into(),
                })?;
            } else {
                super::fields::push(
                    &mut self.graph.unchecked_profiles,
                    ProfileNotChecked {
                        segment: file_ordinal,
                        offset,
                        profile,
                    },
                )
                .map_err(|error| ReadError {
                    offset,
                    failure: error.into(),
                })?;
            }
        }
        self.values
            .set_state_run(segment.state_run.map(|first| first.segment));
        Ok(Some(segment))
    }

    fn observe_lineage(
        &mut self,
        header: Header<'a>,
        offset: usize,
        file_ordinal: u64,
        previous: Option<&Segment<'a>>,
    ) -> Result<bool, ReadError> {
        let (findings, verified) = header.check_lineage(
            file_ordinal,
            previous.map(|previous| (previous.verifier.head(), previous.ordinal)),
        );
        for finding in findings.into_iter().flatten() {
            super::fields::push(&mut self.graph.lineage_findings, (offset, finding)).map_err(
                |error| ReadError {
                    offset,
                    failure: error.into(),
                },
            )?;
        }
        Ok(verified)
    }

    fn next_segment_ordinal(&self) -> u64 {
        self.first_segment
            + (self.graph.segment_authentication.len() + self.graph.skipped_segments.len()) as u64
    }

    fn skip_segment(
        &mut self,
        opener: ReadError,
        header: Option<Header<'_>>,
        opener_length: usize,
    ) -> Result<(), ReadError> {
        let offset = opener.offset;
        let state = header
            .map(OpenerState::from_header)
            .or(match opener.failure {
                ReadFailure::Wire(error) => Some(OpenerState::Unreadable(error)),
                _ => None,
            });
        self.skipped_registry = None;
        self.values.set_state_run(None);
        let ordinal = self.next_segment_ordinal();
        self.observe_proof_opener(ordinal, offset, None)?;
        let bytes = &self.bytes[offset..offset + opener_length];
        let unreadable_resync_displaced = (header.is_none()
            && matches!(
                Item::classify_prefix(bytes, NonZeroU64::MIN),
                Ok(ItemKind::Resync)
            ))
        .then(|| super::header::resync_offset_from_prefix(bytes) != Some(offset as u64));
        self.graph.note_content_omission(offset);
        super::fields::push(
            &mut self.graph.skipped_segments,
            SkippedSegment {
                ordinal,
                opener,
                items: 1,
                opener_length,
                unreadable_resync_displaced,
                state,
            },
        )
        .map_err(|error| ReadError {
            offset,
            failure: error.into(),
        })
    }

    fn count_skipped_item(&mut self) {
        let segment = self
            .graph
            .skipped_segments
            .last_mut()
            .expect("an unlinked walk begins by recording its skipped opener");
        segment.items += 1;
    }

    fn extend_torn_tail(
        &mut self,
        damage: FramingDamage,
        checkpoint: (usize, PayloadBudget),
        segment: Option<&Segment<'a>>,
    ) -> Result<bool, ReadError> {
        let FramingDamage::TornTail { offset, .. } = damage else {
            return Ok(false);
        };
        let Some(extended) = self.append_extension.take() else {
            return Ok(false);
        };
        if offset == 0
            || self.items == self.item_limit
            || self.payload.total_refused()
            || self.formed.total_refused()
            || self.rebuilt.total_refused()
        {
            return Ok(false);
        }
        let item = match Item::first(&extended[offset..]) {
            Ok(Some(item)) => item,
            Ok(None) => return Ok(false),
            Err(error)
                if matches!(
                    error.kind(),
                    DecodeErrorKind::Malformed(_) | DecodeErrorKind::Truncated
                ) =>
            {
                return Ok(false);
            }
            Err(error) => {
                return Err(ReadError {
                    offset,
                    failure: ReadFailure::Framing(error),
                });
            }
        };
        let end = offset + item.bytes().len();
        let Some(filler) = end
            .checked_sub(self.bytes.len())
            .filter(|&length| length != 0)
        else {
            return Ok(false);
        };
        if let Some(segment) = segment
            && segment
                .parity
                .close_refuses_total(
                    self.bytes,
                    self.payload.clone(),
                    self.item_nesting_depth,
                    &segment.direct,
                )
                .map_err(|failure| ReadError { offset, failure })?
        {
            return Ok(false);
        }
        if let Some(repaired) = &mut self.graph.repaired {
            // Keep previously repaired bytes and admit only the newly read tail.
            repaired
                .try_reserve_exact(filler)
                .map_err(|error| ReadError {
                    offset,
                    failure: error.into(),
                })?;
            repaired.extend_from_slice(&extended[self.bytes.len()..end]);
        }
        self.append_filled = Some(FilledAppendTail {
            start: offset as u64,
            filler,
            resynchronizations: self.graph.resynchronizations.len(),
            parity_recoveries: self.graph.parity_recoveries.len(),
        });
        self.bytes = &extended[..end];
        self.graph.state_source.extend_input(self.bytes);
        self.scan = self.item_nesting_depth.map_or_else(
            || ResyncScan::new(self.bytes),
            |depth| ResyncScan::with_depth(self.bytes, depth),
        );
        self.scan.restore_offset(checkpoint.0);
        self.payload = checkpoint.1;
        Ok(true)
    }

    fn read_segment(
        mut self,
        mut segment: Option<Segment<'a>>,
        mut previous_start: usize,
        mut offset: usize,
        mut items: HeldItems<'a>,
    ) -> Result<RdfGraph<'a>, ReadError> {
        let mut held: Option<GraphFrame<'a>> = None;
        while !self.stop_after_segment || self.graph.segment_durability.is_empty() {
            let item = match items.take(&mut self, offset) {
                Ok(Some(item)) => item,
                Ok(None) => break,
                Err(ReadError {
                    offset,
                    failure:
                        ReadFailure::ItemCapacity {
                            limit,
                            boundary,
                            length,
                        },
                }) => {
                    self.graph.item_refusal = Some(ItemRefusal {
                        offset,
                        boundary,
                        length,
                        limit,
                        nesting: false,
                    });
                    break;
                }
                Err(error) if self.stop_at_wire_depth(&error, offset) => break,
                Err(error) => {
                    let checkpoint = self
                        .append_extension
                        .is_some()
                        .then(|| (self.scan.next_offset(), self.payload.clone()));
                    match self.scan_recovery(
                        &error,
                        previous_start + 1,
                        items.region_counted,
                        segment.as_mut(),
                        &mut held,
                    )? {
                        Some(Recovery::Resync(candidate)) => {
                            previous_start = candidate.offset;
                            offset = candidate.offset + candidate.bytes.len();
                            segment = self.resume_segment(error, &candidate, segment.as_mut())?;
                        }
                        Some(Recovery::Parity {
                            offset: start,
                            region_counted,
                            candidate,
                        }) => {
                            previous_start = start;
                            offset = start + candidate.length;
                            let current = segment.as_mut().ok_or(ReadError {
                                offset: start,
                                failure: ReadFailure::MissingContent,
                            })?;
                            self.resume_parity(
                                error.offset..start,
                                region_counted,
                                candidate,
                                current,
                            )?;
                        }
                        None if self.graph.item_refusal.is_some() => break,
                        None => {
                            let Some(damage) = framing_damage(&error, self.bytes.len()) else {
                                return Err(error);
                            };
                            if self.source_failure.is_some()
                                && matches!(damage, FramingDamage::TornTail { .. })
                            {
                                // The partial item could not finish because
                                // the source failed, not because it ended.
                                break;
                            }
                            if let Some(checkpoint) = checkpoint
                                && self.extend_torn_tail(damage, checkpoint, segment.as_ref())?
                            {
                                items = HeldItems::default();
                                continue;
                            }
                            self.graph.framing_tail = Some(damage);
                            if let ReadFailure::Framing(cause) = error.failure {
                                self.graph.framing_tail_cause = Some(cause);
                            }
                            if matches!(damage, FramingDamage::TornTail { .. }) {
                                self.graph.left_out += 1;
                            }
                            break;
                        }
                    }
                    items = HeldItems::default();
                    continue;
                }
            };
            let end = offset + item.bytes().len();
            if let Some(failed) =
                self.observe_item(item, offset..end, &mut held, &mut items, &mut segment)?
            {
                let scan_start = if held.as_ref().is_some_and(GraphFrame::healing) {
                    offset
                } else {
                    previous_start + 1
                };
                let registry = segment.as_ref().map_or(NonZeroU64::MAX, |s| s.registry);
                let candidate = if Item::later_kind(item.bytes(), registry) {
                    None
                } else {
                    match self.count_held_items(end, &mut items) {
                        Ok(()) => match self.scan_resync(scan_start, end) {
                            Ok(candidate) => candidate,
                            Err(RecoveryFailure::Capacity(refused)) => {
                                if let Some(current) = segment.as_mut() {
                                    self.deliver_held(held.take(), current)?;
                                }
                                self.observe_recovery_refusal(refused, offset, segment.as_ref());
                                None
                            }
                            Err(RecoveryFailure::Depth(depth)) => {
                                let boundary = if depth.offset < offset {
                                    previous_start
                                } else {
                                    offset
                                };
                                let error = depth.into();
                                if self.stop_at_wire_depth(&error, boundary) {
                                    self.record_scan_failure(end, &items);
                                    if boundary == offset
                                        && let Some(current) = segment.as_mut()
                                    {
                                        self.discard_witness(held.take(), current)?;
                                    }
                                    break;
                                }
                                return Err(error);
                            }
                        },
                        Err(error) if matches!(error.failure, ReadFailure::ItemCapacity { .. }) => {
                            self.note_unchecked_recovery(scan_start, end);
                            None
                        }
                        Err(error) => return Err(error),
                    }
                };
                if candidate.is_none()
                    && let Some(current) = segment.as_mut()
                {
                    self.deliver_held(held.take(), current)?;
                }
                if let Some(frame) = failed.retained_frame
                    && candidate.is_none()
                {
                    let current = segment.as_mut().ok_or(ReadError {
                        offset,
                        failure: ReadFailure::MissingContent,
                    })?;
                    self.deliver_frame(frame, current)?;
                    previous_start = offset;
                    offset = end;
                    continue;
                }
                let original = ReadError {
                    offset,
                    failure: failed.failure,
                };
                let Some(candidate) = candidate else {
                    if failed.opener {
                        if let Some(mut previous) = segment.take() {
                            self.finish_segment(&mut previous, offset, None)?;
                            if self.stop_after_segment {
                                break;
                            }
                        }
                        self.skip_segment(original, None, end - offset)?;
                    } else if let Some(current) = segment.as_mut() {
                        match (failed.storage_item, &original.failure) {
                            (Some(item), ReadFailure::Wire(error)) => {
                                Self::observe_storage_claim(
                                    offset..end,
                                    item,
                                    Err(*error),
                                    current,
                                )?;
                            }
                            (_, ReadFailure::Classification(_)) => {
                                self.retain_opaque_item(original, end, current)?;
                                self.graph.left_out += 1;
                                if !item.names_closing_hint() {
                                    self.graph.note_content_omission(offset);
                                    current.end.observe_uncommitted();
                                }
                            }
                            _ => return Err(original),
                        }
                    } else {
                        self.count_skipped_item();
                        self.graph.left_out += 1;
                    }
                    previous_start = offset;
                    offset = end;
                    continue;
                };
                if let Some(current) = segment.as_mut() {
                    self.discard_witness(held.take(), current)?;
                }
                previous_start = candidate.offset;
                offset = candidate.offset + candidate.bytes.len();
                segment = self.resume_segment(original, &candidate, segment.as_mut())?;
                items = HeldItems::default();
                continue;
            }
            previous_start = offset;
            offset = end;
        }
        if self.graph.item_refusal.is_none() {
            self.graph.failed_source = self.source_failure.map(|failure| (failure, offset));
        }
        if let Some(current) = segment.as_mut()
            && (!self.stop_after_segment || self.graph.segment_durability.is_empty())
        {
            let through = self
                .graph
                .item_refusal
                .map_or(offset, |refusal| refusal.boundary);
            if self.state_commit_witness.is_some()
                || held.as_ref().is_some_and(|frame| frame.offset < through)
            {
                self.deliver_held(held.take(), current)?;
            }
            self.finish_segment(current, through, None)?;
        }
        let withheld = self.graph.item_refusal.is_some() || self.graph.failed_source.is_some();
        self.graph.end = match (withheld, self.graph.framing_tail) {
            (true, _) => {
                self.graph.rdf = RdfFold::default();
                self.graph.annotation_width_offset = None;
                self.graph.blobs.clear();
                self.graph.external_blobs.clear();
                self.graph.reference_findings.clear();
                self.graph.frame_failures.retain(|error| {
                    !matches!(
                        error.failure,
                        ReadFailure::Definitions(_) | ReadFailure::Rows(_)
                    )
                });
                FileEnd::NotRead
            }
            (_, Some(FramingDamage::Undelimitable { .. })) => FileEnd::Undelimitable,
            (_, Some(FramingDamage::TornTail { .. })) => FileEnd::Torn,
            (_, None) => segment
                .as_ref()
                .map_or(FileEnd::NoCommit, |segment| segment.end),
        };
        if !withheld {
            self.graph.labelling_size = Some(self.labelling_size);
            self.fold_blob_claims().map_err(|error| ReadError {
                offset,
                failure: error.into(),
            })?;
            self.graph.references = self
                .reference_claims
                .finish(
                    &mut self.graph.rdf,
                    &self.frame_owners,
                    &self.graph.blob_set,
                    &self.graph.state_source.commits,
                    self.graph
                        .operations
                        .as_mut()
                        .and_then(super::state::operations::Operations::origins),
                )
                .map_err(|failure| ReadError {
                    offset,
                    failure: ReadFailure::Fold(failure),
                })?;
        } else {
            self.graph.state_source = StateSource::default();
            self.graph.own_segments = OwnSegments::default();
            if self.source_failure.is_some() {
                self.graph.blob_set.clear();
                self.graph.blob_length_conflicts.clear();
                self.graph.snapshot_publications.clear();
                self.graph.repaired = None;
            }
        }
        let full_read = !withheld && !self.stop_after_segment && !self.state_replay;
        let observations_complete = full_read
            && !self.payload.total_refused()
            && !self.formed.total_refused()
            && !self.rebuilt.total_refused();
        let framed = offset == self.bytes.len() && self.graph.framing_tail.is_none();
        if matches!(self.closing_read, orphan::ClosingRead::Observe)
            && observations_complete
            && framed
            && let Some(segment) = segment.as_mut()
        {
            self.graph.capture_closing_prefix(segment, offset)?;
        }
        self.graph.visibility = self.visibility.finish_with(None);
        self.graph.order_content_findings();
        self.graph.frame_failures.sort_unstable_by_key(|error| {
            let detail = match error.failure {
                ReadFailure::UnknownFrame(_) => 2,
                ReadFailure::PayloadDamage(_) | ReadFailure::PayloadRefusal(_) => 1,
                _ => 0,
            };
            (error.offset, detail)
        });
        if !self.stop_after_segment {
            self.past.finish(self.bytes, &mut self.graph.resync_openers);
        }
        self.graph
            .profile_violations
            .sort_unstable_by_key(|finding| finding.key());
        self.graph.append_tail = AppendReadTail {
            last_segment: segment
                .as_ref()
                .filter(|_| !withheld)
                .map(|segment| (*segment.verifier.head(), segment.ordinal)),
            #[cfg(test)]
            complete: observations_complete && self.items < self.item_limit,
            changed_healing_witness: self
                .append_filled
                .as_ref()
                .is_some_and(|tail| self.append_healing_witness == Some(tail.start as usize)),
            filled: self.append_filled,
        };
        self.graph.whole_read_charge = WholeReadCharge {
            items: self.items,
            decoded: self.payload.charged(),
            rebuilt: self.rebuilt.admitted(),
            formed: self.formed.charged(),
            cryptographic_units: self.cryptographic_initial - self.cryptographic.remaining(),
            ..WholeReadCharge::default()
        };
        let selection = !self.graph.summaries.is_empty()
            || self.graph.summary_rows.is_some()
            || self.graph.substrings.is_some()
            || self.graph.source_indexes.is_some();
        if observations_complete
            && framed
            && (!selection
                || (self.graph.skipped_segments.is_empty()
                    && self
                        .graph
                        .readable_openers
                        .iter()
                        .all(|(_, _, state)| state.current())))
        {
            // Both records are retained as each settled frame is delivered.
            // A held frame is delivered before its witness and an opener
            // finishes the prior segment before starting the next one.
            super::summary::SummaryEvidence::authorize(
                &mut self.graph.summaries,
                &self.graph.signatures,
            );
            if let Some(substrings) = &mut self.graph.substrings {
                substrings.authorize(&self.graph.signatures);
            }
            if let Some((_, sources)) = &mut self.graph.source_indexes {
                binding_sources::authorize(sources, &self.graph.signatures);
            }
        } else {
            // A later aggregate refusal leaves earlier clear units readable.
            // A framing stop withholds the occurrence directory itself.
            if !full_read || !framed {
                self.graph.substrings = None;
            } else if let Some(substrings) = &mut self.graph.substrings {
                substrings.scans_only(
                    self.graph
                        .readable_openers
                        .iter()
                        .filter_map(|(ordinal, _, state)| state.current().then_some(*ordinal)),
                );
            }
            self.graph.summary_rows = None;
            self.graph.source_indexes = None;
        }
        Ok(self.graph)
    }

    fn finish_segment(
        &mut self,
        segment: &mut Segment<'a>,
        offset: usize,
        complete_prefix_end: Option<usize>,
    ) -> Result<(), ReadError> {
        self.settle_keys(segment, None)
            .map_err(|failure| ReadError { offset, failure })?;
        segment
            .seal_layout
            .publish_states(&mut self.graph.state_source.commits, true)
            .map_err(|failure| ReadError { offset, failure })?;
        std::mem::take(&mut segment.members)
            .finish(&mut self.graph.sealed_member_findings)
            .map_err(|e| ReadError {
                offset,
                failure: e.into(),
            })?;
        let findings = segment.keys.take_findings();
        self.graph
            .key_findings
            .try_reserve(findings.len())
            .map_err(|e| ReadError {
                offset,
                failure: ReadFailure::from(e),
            })?;
        self.graph
            .key_findings
            .extend(findings.into_iter().map(|f| (segment.file_ordinal, f)));
        self.flush_rows(segment, false)?;
        self.settle_reference_frames(segment, false, offset)?;
        self.visibility.settle(&segment.authentication);
        let end = if matches!(
            self.graph.framing_tail,
            Some(FramingDamage::Undelimitable { .. })
        ) {
            self.bytes.len()
        } else {
            // A scanned opener can start inside the complete item immediately
            // before framing failed. Compare that item at its full extent.
            complete_prefix_end.map_or(offset, |end| end.max(offset))
        };
        if self.source_failure.is_none() {
            let size = segment.labelling.size(self.blob_claims.len());
            self.labelling_size += size;
            self.graph.own_segments.finish(
                segment.file_ordinal,
                size,
                self.graph.frame_wire.len(),
                end,
            );
        }
        let read_error = |error: std::collections::TryReserveError| ReadError {
            offset,
            failure: error.into(),
        };
        if let Some(finding) = segment
            .stream_cadence
            .take()
            .and_then(|mut cadence| cadence.close(segment.file_ordinal))
        {
            super::fields::push(&mut self.graph.profile_violations, finding).map_err(read_error)?;
        }
        let mut parity_profile = segment.parity.take_profile_findings();
        self.graph
            .profile_violations
            .try_reserve(parity_profile.len())
            .map_err(read_error)?;
        self.graph.profile_violations.append(&mut parity_profile);
        if !self.stop_after_segment {
            segment
                .parity
                .finish(
                    self.bytes,
                    &mut self.graph.parity_findings,
                    &mut self.graph.repaired,
                    &mut self.payload,
                    self.item_nesting_depth,
                    &segment.direct,
                )
                .map_err(|failure| ReadError { offset, failure })?;
        }
        segment
            .index_storage
            .finish(
                segment.file_ordinal,
                segment.parity.item_count(),
                &mut self.graph.index_storage_findings,
            )
            .map_err(read_error)?;
        if let Some(publication) = segment.snapshot.publication()
            && publication.0 == end as u64
        {
            super::fields::push(&mut self.graph.snapshot_publications, publication)
                .map_err(read_error)?;
        }
        segment
            .unit_usage
            .report(&mut self.graph.unreferenced_units)
            .map_err(read_error)?;
        self.settle_state_recipe_units(segment);
        super::fields::push(
            &mut self.graph.segment_authentication,
            segment.authentication.summary(segment.file_ordinal),
        )
        .map_err(read_error)?;
        super::fields::push(&mut self.graph.segment_durability, segment.durability)
            .map_err(read_error)
    }

    fn retain_opaque_item(
        &mut self,
        error: ReadError,
        end: usize,
        segment: &mut Segment<'a>,
    ) -> Result<(), ReadError> {
        let offset = error.offset;
        segment.dictionary.mark_doubt();
        let position = segment.parity.item_count();
        segment
            .parity
            .opaque_extent(offset..end)
            .and_then(|()| {
                super::fields::push(
                    &mut self.graph.opaque_item_locations,
                    OpaqueItemLocation {
                        segment: segment.file_ordinal,
                        position,
                        offset,
                        length: end - offset,
                    },
                )
            })
            .and_then(|()| super::fields::push(&mut self.graph.opaque_items, error))
            .map_err(|cause| ReadError {
                offset,
                failure: cause.into(),
            })
    }

    fn observe_storage_claim(
        extent: Range<usize>,
        item: IndexStorageItem,
        claim: Result<bool, WireError>,
        segment: &mut Segment<'a>,
    ) -> Result<(), ReadError> {
        let offset = extent.start;
        segment
            .index_storage
            .observe(
                offset,
                extent.len(),
                segment.parity.item_count(),
                item,
                claim,
            )
            .and_then(|()| segment.parity.other_item(extent))
            .map_err(|error| ReadError {
                offset,
                failure: error.into(),
            })
    }

    fn count_item(&mut self, offset: usize) -> Result<(), ReadError> {
        self.check_item_limit(offset)?;
        self.items += 1;
        Ok(())
    }

    fn check_item_limit(&self, offset: usize) -> Result<(), ReadError> {
        if self.items == self.item_limit && offset < self.scan_end() {
            return Err(ReadError {
                offset,
                failure: ReadFailure::ItemCapacity {
                    limit: self.item_limit,
                    boundary: offset,
                    length: self.bytes.len() - offset,
                },
            });
        }
        Ok(())
    }

    fn next_item(&self, offset: usize) -> Result<Option<Item<'a>>, ReadError> {
        self.check_item_limit(offset)?;
        let end = self.scan_end();
        if offset >= end {
            return Ok(None);
        }
        self.delimit_item(end, offset)
    }

    fn delimit_item(&self, end: usize, offset: usize) -> Result<Option<Item<'a>>, ReadError> {
        let Some(limit) = self.initial_nesting_depth.or(self.item_nesting_depth) else {
            return delimit(&self.bytes[..end], offset);
        };
        Item::first_with_depth(&self.bytes[offset..end], limit).map_err(|error| {
            let error_offset = usize::try_from(error.offset()).unwrap_or(usize::MAX);
            let (reported_offset, failure) = match error.kind() {
                DecodeErrorKind::Depth { limit } if self.initial_nesting_depth.is_some() => (
                    offset.saturating_add(error_offset),
                    ReadFailure::DetectionDepth {
                        required: limit.saturating_add(1),
                        limit,
                        cause: error,
                    },
                ),
                DecodeErrorKind::Depth { limit } => (
                    offset.saturating_add(error_offset),
                    ReadFailure::ItemDepth {
                        required: limit.saturating_add(1),
                        limit,
                        cause: error,
                    },
                ),
                _ => (offset, ReadFailure::Framing(error)),
            };
            ReadError {
                offset: reported_offset,
                failure,
            }
        })
    }

    fn admit_body_nesting(&self, bytes: &'a [u8], offset: usize) -> Result<(), ReadError> {
        let Some(limit) = self.item_nesting_depth else {
            return Ok(());
        };
        match Item::first_with_depth(bytes, limit) {
            Ok(Some(_)) => Ok(()),
            Err(error) if matches!(error.kind(), DecodeErrorKind::Depth { .. }) => {
                let error_offset = usize::try_from(error.offset()).unwrap_or(usize::MAX);
                Err(ReadError {
                    offset: offset.saturating_add(error_offset),
                    failure: ReadFailure::ItemDepth {
                        required: limit.saturating_add(1),
                        limit,
                        cause: error,
                    },
                })
            }
            Err(error) => Err(ReadError {
                offset,
                failure: ReadFailure::Framing(error),
            }),
            Ok(_) => Err(ReadError {
                offset,
                failure: ReadFailure::Empty,
            }),
        }
    }

    fn observe_item(
        &mut self,
        item: Item<'a>,
        extent: Range<usize>,
        held: &mut Option<GraphFrame<'a>>,
        items: &mut HeldItems<'a>,
        active: &mut Option<Segment<'a>>,
    ) -> Result<Option<FailedItem<'a>>, ReadError> {
        let offset = extent.start;
        let registry = active
            .as_ref()
            .map_or(NonZeroU64::MAX, |segment| segment.registry);
        let kind = match item.classify(registry) {
            Ok(kind) => kind,
            Err(error) => {
                return Ok(Some(FailedItem {
                    failure: ReadFailure::Classification(error),
                    retained_frame: None,
                    storage_item: None,
                    opener: false,
                }));
            }
        };
        if matches!(kind, ItemKind::Header | ItemKind::Resync) {
            let header = match decode_opener(item) {
                Ok(header) => header,
                Err(failure) => {
                    return Ok(Some(FailedItem {
                        failure,
                        retained_frame: None,
                        storage_item: None,
                        opener: true,
                    }));
                }
            };
            if let Some(previous) = active.as_mut() {
                self.deliver_held(held.take(), previous)?;
                self.finish_segment(previous, offset, None)?;
                if self.stop_after_segment {
                    return Ok(None);
                }
            }
            // The lookahead queue can already contain items after this
            // opener. State replay must charge those items at delivery.
            let items_at_opener =
                self.items - items.complete.len() as u64 - u64::from(items.region_counted);
            *active = self.open_segment(
                header,
                extent.clone(),
                active.as_ref(),
                ResyncReach::Walked,
                items_at_opener,
            )?;
            self.remember_own_segment(active.as_ref(), header, extent, ResyncReach::Walked, items)?;
            return Ok(None);
        }
        let framing_error = |error| ReadError {
            offset,
            failure: ReadFailure::Framing(error),
        };
        let Some(segment) = active.as_mut() else {
            if kind == ItemKind::Frame
                && let Some(envelope) = item.frame().map_err(framing_error)?
            {
                let code = envelope.read_field(FrameField::FrameType).uint().ok();
                self.graph.profile_suppressions +=
                    u64::from(code == Some(FrameType::Suppress as u64));
                self.visibility.observe(code, self.skipped_registry);
            }
            self.count_skipped_item();
            self.graph.left_out += 1;
            return Ok(None);
        };
        match kind {
            ItemKind::Frame => {
                let envelope = item.frame().map_err(framing_error)?.ok_or(ReadError {
                    offset,
                    failure: ReadFailure::MissingContent,
                })?;
                let predecessor = held
                    .as_ref()
                    .and_then(|frame| frame.checked.link.effective_identifier.as_ref())
                    .unwrap_or_else(|| segment.verifier.predecessor());
                // A frame witnessing a healing cannot heal from its own successor.
                let witness = if !held.as_ref().is_some_and(GraphFrame::healing) {
                    items
                        .peek(self, extent.end)
                        .map(Item::frame)
                        .transpose()
                        .map_err(framing_error)?
                        .flatten()
                } else {
                    None
                };
                let wire = envelope.check_wire(predecessor, witness.as_ref(), registry);
                if wire.link.state == LinkState::Broken
                    && witness.is_none()
                    && !held.as_ref().is_some_and(GraphFrame::healing)
                    && let Some(extended) = self.append_extension
                    && let Ok(Some(next)) = Item::first(&extended[extent.end..])
                    && extent.end + next.bytes().len() > self.bytes.len()
                    && let Ok(Some(witness)) = next.frame()
                    && envelope
                        .check_wire(predecessor, Some(&witness), registry)
                        .link
                        != wire.link
                {
                    self.append_healing_witness = Some(extent.end);
                }
                let framed = wire.passes_framing();
                if framed {
                    self.deliver_held(held.take(), segment)?;
                }
                // A held frame is delivered above when this one is framed;
                // otherwise it still takes the position before this one.
                let prior = held
                    .as_ref()
                    .filter(|f| f.checked.link.effective_identifier.is_some());
                let position = segment.verifier.ordinary_count() + u64::from(prior.is_some());
                let targets = WithHeld {
                    earlier: segment.direct.before(position),
                    held: prior.map(|f| Observed {
                        envelope: &f.envelope,
                        malformed: f.checked.malformed.is_some(),
                        link: f.checked.link.state,
                        payload: ObservedPayload::of(&f.checked.payload.state),
                    }),
                };
                self.payload.at_frame(
                    segment.verifier.next_term(),
                    segment.summaries.summary_window(position),
                );
                let checked = envelope
                    .check_prepared_with(&wire, &mut self.payload, &targets)
                    .map_err(|error| ReadError {
                        offset,
                        failure: ReadFailure::Segment(SegmentCheckError::Payload(error)),
                    })?;
                let frame = GraphFrame {
                    offset,
                    witness_bytes: witness.as_ref().map_or(0, |frame| frame.bytes().len()),
                    decoded_through: self.payload.charged(),
                    items_through: self.items
                        - items.complete.len() as u64
                        - u64::from(items.region_counted),
                    envelope,
                    checked,
                };
                if !framed {
                    // Independent payload checks occur before an attempted scan.
                    let kind = frame.checked.kind;
                    let failure = match kind {
                        Some(
                            kind @ (FrameType::Index
                            | FrameType::StructuralIndex
                            | FrameType::Parity),
                        ) => ReadFailure::Frame(kind),
                        _ => frame
                            .checked
                            .malformed
                            .map_or(ReadFailure::BrokenLink, ReadFailure::Wire),
                    };
                    return Ok(Some(FailedItem {
                        failure,
                        retained_frame: Some(frame),
                        storage_item: None,
                        opener: false,
                    }));
                }
                // The next loss can expose a candidate inside a passing
                // frame. Only a frame longer than the depth limit can
                // contain the candidate's first refused byte (P7 §3.1).
                if frame.healing()
                    || (!self.state_replay
                        && extent.end < self.bytes.len()
                        && extent.len() > super::NESTING_LIMIT)
                {
                    *held = Some(frame);
                } else {
                    self.deliver_frame(frame, segment)?;
                }
            }
            ItemKind::Offsets | ItemKind::Locator | ItemKind::SnapshotLocator => {
                // A malformed hint can expose a refusal inside its predecessor.
                // Compare lengths including that pending frame, and settle it
                // only after the hint passes its wire grammar.
                let (item, claim) = if kind == ItemKind::Offsets {
                    let claim = item.offsets_match_wire(
                        segment
                            .parity
                            .item_lengths()
                            .map(|length| length as u64)
                            .chain(held.as_ref().map(|f| f.envelope.bytes().len() as u64)),
                    );
                    if claim.is_ok() {
                        self.deliver_held(held.take(), segment)?;
                    }
                    (IndexStorageItem::Offsets, claim)
                } else {
                    let snapshot = kind == ItemKind::SnapshotLocator;
                    let (hint, distance) = if snapshot {
                        (IndexStorageItem::SnapshotLocator, item.snapshot_distance())
                    } else {
                        (IndexStorageItem::Locator, item.locator_distance())
                    };
                    if distance.is_ok() {
                        self.deliver_held(held.take(), segment)?;
                    }
                    let claim = distance.map(|distance| {
                        if snapshot {
                            segment
                                .snapshot
                                .locate(offset as u64, segment.parity.item_count() as u64, distance)
                                .is_ok()
                        } else {
                            segment.index_storage.locator_matches(offset, distance)
                        }
                    });
                    (hint, claim)
                };
                if let Err(error) = claim {
                    return Ok(Some(FailedItem {
                        failure: ReadFailure::Wire(error),
                        retained_frame: None,
                        storage_item: Some(item),
                        opener: false,
                    }));
                }
                self.settle_keys(segment, None)
                    .map_err(|failure| ReadError { offset, failure })?;
                Self::observe_storage_claim(extent, item, claim, segment)?;
            }
            ItemKind::Unknown(_) => {
                self.deliver_held(held.take(), segment)?;
                self.settle_keys(segment, None)
                    .map_err(|failure| ReadError { offset, failure })?;
                self.retain_opaque_item(
                    ReadError {
                        offset,
                        failure: ReadFailure::Item(kind),
                    },
                    extent.end,
                    segment,
                )?;
                self.graph.left_out += 1;
                self.graph.note_content_omission(offset);
                segment.end.observe_uncommitted();
            }
            ItemKind::Header | ItemKind::Resync => {
                unreachable!("the segment walk opens a new segment before checking content");
            }
        }
        Ok(None)
    }

    /// Recovery or a wire depth refusal discards the sole witness.
    /// The preceding frame is still decided under its stored identifier.
    fn discard_witness(
        &mut self,
        held: Option<GraphFrame<'a>>,
        segment: &mut Segment<'a>,
    ) -> Result<(), ReadError> {
        if let Some(mut frame) = held {
            if frame.healing() {
                let link = &mut frame.checked.link;
                link.state = LinkState::Broken;
                link.effective_identifier = link.stored_identifier.or(link.computed_identifier);
            }
            self.deliver_frame(frame, segment)?;
        }
        Ok(())
    }

    fn deliver_held(
        &mut self,
        held: Option<GraphFrame<'a>>,
        segment: &mut Segment<'a>,
    ) -> Result<(), ReadError> {
        if let Some(held) = held {
            self.deliver_frame(held, segment)?;
        }
        Ok(())
    }

    fn deliver_frame(
        &mut self,
        frame: GraphFrame<'a>,
        segment: &mut Segment<'a>,
    ) -> Result<(), ReadError> {
        let GraphFrame {
            offset,
            witness_bytes,
            decoded_through,
            items_through,
            envelope,
            checked,
        } = frame;
        let kind = checked.kind;
        if segment.registry.get() >= 2 && matches!(kind, Some(FrameType::Sealed | FrameType::Keys))
        {
            self.begin_sealed_layout(segment)
                .map_err(|failure| ReadError { offset, failure })?;
        }
        let seal_index = (segment.registry.get() >= 2)
            .then(|| super::sealing::envelope_index(&envelope))
            .flatten();
        if !envelope.transparent() {
            self.settle_keys(
                segment,
                seal_index.map(|index| (index, segment.parity.item_count() as u64)),
            )
            .map_err(|failure| ReadError { offset, failure })?;
        }
        let ordinal = segment.verifier.ordinary_count();
        if checked.link.effective_identifier.is_some() {
            segment
                .direct
                .record(
                    ordinal,
                    &Observed {
                        envelope: &envelope,
                        malformed: checked.malformed.is_some(),
                        link: checked.link.state,
                        payload: ObservedPayload::of(&checked.payload.state),
                    },
                )
                .map_err(|error| ReadError {
                    offset,
                    failure: ReadFailure::Segment(SegmentCheckError::Payload(error)),
                })?;
        }
        if segment.registry.get() >= 2 && !envelope.transparent() {
            segment
                .members
                .layout
                .envelope(
                    checked.link.effective_identifier.map(|_| ordinal),
                    kind == Some(FrameType::Sealed),
                    seal_index,
                    segment.keys.len(),
                )
                .map_err(|e| ReadError {
                    offset,
                    failure: e.into(),
                })?;
        }
        if let Some(index) = seal_index {
            if self
                .sealing
                .is_some_and(|inputs| segment.keys.can_open(index, inputs))
            {
                segment
                    .members
                    .envelope(index, ordinal, offset)
                    .map_err(|e| ReadError {
                        offset,
                        failure: e.into(),
                    })?;
            }
            segment.keys.observe_seal(index).map_err(|e| ReadError {
                offset,
                failure: e.into(),
            })?;
        }
        self.visibility
            .observe(checked.frame_type, Some(segment.registry));
        self.graph.profile_suppressions +=
            u64::from(checked.frame_type == Some(FrameType::Suppress as u64));
        let wire = self.graph.frame_wire.len();
        self.retain_frame_wire(FrameWireResult {
            class: checked.link.frame_class(
                envelope.transparent(),
                checked.frame_type,
                segment.registry,
            ),
            closing_index: checked
                .frame_type
                .is_some_and(|code| FrameType::code_is_closing_index(code, segment.registry)),
            detached: segment.verifier.predecessor() != segment.verifier.head(),
            malformed: checked.malformed.is_some()
                && checked.frame_type != Some(FrameType::Parity as u64),
            critical: envelope.read_field(FrameField::Critical).boolean().ok(),
            segment: segment.file_ordinal,
            position: segment.parity.item_count(),
            offset,
            length: envelope.bytes().len(),
            frame_type: checked.frame_type,
            decoded_length: envelope.read_field(FrameField::DecodedLength).uint().ok(),
            content_length: envelope.field_length(FrameField::Content),
            payload_length: envelope.field_length(FrameField::Payload),
            signatures_length: envelope.field_length(FrameField::Signatures),
            profile: FrameProfileFacts {
                valid_commit: false,
                signatures_valid: checked.signatures_valid,
                stored_payload_length: envelope.stored_payload_length(),
            },
            link: checked.link.state,
            payload: PayloadOutcome::from(&checked.payload.state),
            stored: checked.payload.stored,
            fold: FrameFold::NotContent,
        })
        .map_err(|error| ReadError {
            offset,
            failure: error.into(),
        })?;
        let ordinary = !envelope.transparent();
        let effective = checked.link.effective_identifier;
        let link = checked.link.state;
        let position = segment.parity.item_count();
        if ordinary && let Some(identifier) = effective {
            let location = FrameLocation {
                segment: segment.file_ordinal,
                position,
                offset,
            };
            self.frame_owners
                .observe(identifier, location, checked.link.state)
                .map_err(|error| ReadError {
                    offset,
                    failure: error.into(),
                })?;
        }
        let covered = effective.is_some();
        let left_out = self.graph.left_out;
        let mut valid_commit = false;
        match self.observe_frame(envelope, checked, (offset, items_through), segment) {
            Ok(true) => {
                valid_commit = true;
                self.graph.frame_wire[wire].profile.valid_commit = true;
                self.flush_rows(segment, true)?;
                self.settle_reference_frames(segment, true, offset)?;
            }
            Ok(false) => {}
            Err(failure @ ReadFailure::Content(ContentError::UnknownEnumeration { .. })) => {
                if kind.is_some_and(FrameType::critical) {
                    segment.verifier.stop_content();
                }
                if covered {
                    segment.index_content.opaque_frame(kind);
                }
                self.graph.left_out += 1;
                self.graph
                    .retain_content_failure(offset, failure)
                    .map_err(|error| ReadError {
                        offset,
                        failure: error.into(),
                    })?;
            }
            Err(failure) => return Err(ReadError { offset, failure }),
        }
        if matches!(kind, Some(FrameType::Index | FrameType::StructuralIndex))
            && segment.registry.get() >= 2
            && !segment.seal_layout.sealed
        {
            segment
                .seal_layout
                .observe_index(wire, self.graph.left_out == left_out);
        }
        if ordinary {
            // A recognized parity frame remains not_content despite wire damage.
            let usable = kind == Some(FrameType::Parity) || (covered && link != LinkState::Broken);
            self.graph.ordinary_folds[wire] = Some(usable && self.graph.left_out == left_out);
            if segment.registry >= super::snapshot::transport::REGISTRY {
                let fact = super::summary::Fact::of(
                    kind,
                    kind.is_none(),
                    usable && self.graph.left_out == left_out,
                );
                segment
                    .summary_store
                    .frame(ordinal, self.graph.frame_wire[wire].class, fact)
                    .map_err(|error| ReadError {
                        offset,
                        failure: error.into(),
                    })?;
            }
            if self.graph.left_out != left_out || link == LinkState::Broken {
                segment.state_run = None;
            }
            if kind == Some(FrameType::Commit)
                && let Some(identifier) = effective
            {
                let state = segment.state_run.filter(|_| valid_commit).map(|first| {
                    self.named_run(
                        first,
                        FrameLocation {
                            segment: segment.file_ordinal,
                            position,
                            offset,
                        },
                        envelope.bytes().len(),
                        decoded_through,
                        (link == LinkState::Healed).then_some(witness_bytes),
                    )
                });
                if let Some(state) = state
                    && segment.seal_layout.has_pending_index()
                {
                    super::fields::push(
                        &mut segment.seal_layout.awaiting_states,
                        (identifier, state),
                    )
                    .map_err(|e| ReadError {
                        offset,
                        failure: e.into(),
                    })?;
                } else {
                    self.graph
                        .state_source
                        .commits
                        .record_commit(identifier, state)
                        .map_err(|failure| ReadError {
                            offset,
                            failure: ReadFailure::Fold(failure),
                        })?;
                }
            }
        }
        Ok(())
    }

    fn retain_frame_wire(
        &mut self,
        frame: FrameWireResult,
    ) -> Result<(), std::collections::TryReserveError> {
        self.graph.ordinary_folds.try_reserve(1)?;
        super::fields::push(&mut self.graph.frame_wire, frame)?;
        self.graph.ordinary_folds.push(None);
        Ok(())
    }

    fn observe_frame(
        &mut self,
        frame: FrameEnvelope<'a>,
        checked: FrameCheck<'a>,
        (offset, items_through): (usize, u64),
        segment: &mut Segment<'a>,
    ) -> Result<bool, ReadFailure> {
        let mut checked = checked;
        let kind = checked.kind;
        let forbidden_index = matches!(kind, Some(FrameType::Index | FrameType::StructuralIndex))
            && segment.seal_layout.sealed;
        if forbidden_index {
            checked
                .malformed
                .get_or_insert(super::sealing::FORBIDDEN_INDEX);
        }
        let accelerator = matches!(
            kind,
            Some(FrameType::Index | FrameType::StructuralIndex | FrameType::Parity)
        );
        let broken = checked.link.state == LinkState::Broken;
        let failed_wire = broken || checked.malformed.is_some();
        let opaque = !accelerator
            && (failed_wire || !matches!(checked.payload.state, PayloadState::Verified(_)));
        if matches!(kind, Some(FrameType::Index | FrameType::StructuralIndex))
            && failed_wire
            && let PayloadState::Unchecked(refusal @ PayloadRefusal::TotalDecoded(_)) =
                checked.payload.state
        {
            super::fields::push(
                &mut self.graph.frame_failures,
                ReadError {
                    offset,
                    failure: ReadFailure::PayloadRefusal(refusal),
                },
            )?;
        }
        if kind != Some(FrameType::Parity) && checked.payload.stored == Some(StoredState::Mismatch)
        {
            super::fields::push(&mut self.graph.stored_digest_mismatches, offset)?;
        }
        let position = segment.verifier.ordinary_count();
        // The frame consumes the current anchor. Consecutive recoveries can
        // change it before another ordinary frame is retained.
        if checked.link.effective_identifier.is_some()
            && segment.verifier.predecessor() != segment.verifier.head()
        {
            segment.authentication.begin_run(position);
        }
        let stopped = segment.verifier.content_stopped();
        let mut checked = segment
            .verifier
            .accept_checked(
                &frame,
                checked,
                &self.payload,
                Some(&segment.index_content),
                self.proof_observation
                    .as_deref_mut()
                    .and_then(|proof| proof.segment(segment.file_ordinal)),
            )
            .map_err(ReadFailure::Segment)?;
        let fold = FrameFold::wire_checks(
            kind,
            checked.frame.unknown_type,
            (!frame.transparent()).then_some(checked.frame.link.state),
            checked.frame.malformed.is_some(),
            super::parity::ParityPayload::from(&checked.frame.payload.state),
            stopped,
            matches!(checked.parity, Some(ParityCheck::UnknownGeometry { .. })),
        );
        let report = self
            .graph
            .frame_wire
            .last_mut()
            .ok_or(ReadFailure::MissingContent)?;
        report.fold = fold;
        if forbidden_index || matches!(checked.index, Some(Err(ContentError::Malformed(_)))) {
            report.record_opaque(OpaqueReason::Malformed);
        } else if matches!(
            checked.index,
            Some(Err(ContentError::UnknownEnumeration { .. }))
        ) {
            report.record_opaque(OpaqueReason::UnknownFrameType);
        }
        if let Some(Err(error)) = &checked.index {
            self.graph.record_content_error(offset, error)?;
        }
        if let Some(findings) = FrameWireFindings::from_check(
            segment.file_ordinal,
            segment.parity.item_count(),
            &checked.frame,
        ) {
            super::fields::push(&mut self.graph.frame_wire_findings, findings)?;
        }
        if segment.registry.get() >= super::snapshot::transport::REGISTRY.get() {
            segment.snapshot.frame(
                offset as u64,
                segment.parity.item_count() as u64,
                &segment.header_identifier,
                &frame,
                super::snapshot::linked_payload(
                    checked.frame.link,
                    match &checked.frame.payload.state {
                        PayloadState::Verified(bytes) => Some(bytes),
                        _ => None,
                    },
                    matches!(checked.frame.payload.state, PayloadState::Unchecked(_)),
                    checked.frame.payload.stored,
                    checked.frame.malformed,
                ),
                checked.commit.map(|c| c.valid),
            );
        }
        let omitted = if kind == Some(FrameType::Parity) {
            matches!(checked.parity, Some(ParityCheck::UnknownGeometry { .. }))
        } else {
            stopped
                || (broken && !frame.transparent())
                || checked.frame.malformed.is_some()
                || checked.frame.unknown_type.is_some()
                || !matches!(checked.frame.payload.state, PayloadState::Verified(_))
                || checked.index.as_ref().is_some_and(Result::is_err)
        };
        self.graph.left_out += u64::from(omitted);
        let committed = checked.commit.is_some_and(|commit| commit.valid);
        let authenticates = self.observe_signatures(frame, &checked, offset, position, segment)?;
        let covered = checked.frame.link.effective_identifier.is_some();
        if covered
            && let Some(cadence) = &mut segment.stream_cadence
            && let Some(finding) = cadence.frame(
                segment.file_ordinal,
                segment.parity.item_count() as u64,
                committed,
            )
        {
            super::fields::push(&mut self.graph.profile_violations, finding)?;
        }
        let counted = covered && !kind.is_some_and(FrameType::is_closing_index);
        if counted {
            segment
                .authentication
                .count_frame(*segment.verifier.head(), !broken);
        }
        if authenticates {
            segment.authentication.authenticate(committed);
        }
        if committed {
            segment.durability.committed_frames = segment.verifier.ordinary_count();
            segment.durability.uncommitted_tail = None;
            segment.end.observe_commit(authenticates);
        } else if !frame.transparent() && !kind.is_some_and(FrameType::is_closing_index) {
            segment.end.observe_uncommitted();
            if counted {
                let tail =
                    segment
                        .durability
                        .uncommitted_tail
                        .get_or_insert_with(|| UncommittedTail {
                            position: segment.parity.item_count(),
                            count: 0,
                        });
                tail.count += 1;
            }
        }
        if let Some(commit) = checked.commit.filter(|commit| !commit.valid) {
            let findings = if segment.verifier.incomplete_prefix() {
                &mut self.graph.interrupted_commits
            } else {
                &mut self.graph.invalid_commits
            };
            super::fields::push(findings, (offset, commit))?;
        }
        if !frame.transparent() {
            let wire = &checked.frame;
            let passes = super::parity::ordinary_item_passes(
                wire.link.state,
                wire.malformed.is_some() || checked.index.as_ref().is_some_and(Result::is_err),
                wire.payload.stored,
                matches!(wire.payload.state, PayloadState::Verified(_)),
            );
            segment.parity.ordinary(
                offset..offset + frame.bytes().len(),
                wire.link.state,
                passes,
                wire.link.effective_identifier,
            )?;
        } else {
            segment
                .parity
                .other_item(offset..offset + frame.bytes().len())?;
        }
        if broken && !frame.transparent() {
            segment.dictionary.mark_broken_link();
        }
        let unknown = checked.frame.unknown_type;
        if stopped
            && (kind != Some(FrameType::Parity)
                || matches!(checked.parity, Some(ParityCheck::UnknownGeometry { .. })))
        {
            super::fields::push(&mut self.graph.stopped_frames, offset)?;
        }
        if let Some(unknown) = unknown {
            self.graph.note_content_omission(offset);
            super::fields::push(
                &mut self.graph.frame_failures,
                ReadError {
                    offset,
                    failure: ReadFailure::UnknownFrame(unknown),
                },
            )?;
        }
        if opaque {
            if covered {
                segment.index_content.opaque_frame(kind);
            }
            if kind != Some(FrameType::Commit) {
                self.graph.note_content_omission(offset);
            }
            if !stopped && let Some(reservation) = &checked.terms {
                segment
                    .dictionary
                    .observe_terms(&mut self.graph.rdf, reservation, None, &self.values)
                    .map_err(ReadFailure::Fold)?;
            } else if kind == Some(FrameType::Terms) {
                segment.dictionary.forget_term_order();
            }
            let primary = checked
                .frame
                .malformed
                .map(ReadFailure::Wire)
                .or_else(|| broken.then_some(ReadFailure::BrokenLink));
            let payload = match checked.frame.payload.state {
                PayloadState::Verified(_) => None,
                PayloadState::Damaged(PayloadDamage::Malformed) if primary.is_some() => None,
                state => Some(payload_failure(state)),
            };
            for failure in [primary, payload].into_iter().flatten() {
                super::fields::push(
                    &mut self.graph.frame_failures,
                    ReadError { offset, failure },
                )?;
            }
            return Ok(committed);
        }
        if unknown.is_some() {
            return Ok(committed);
        }
        let kind = kind.ok_or(ReadFailure::MissingContent)?;
        if stopped
            && !matches!(
                kind,
                FrameType::Commit
                    | FrameType::Parity
                    | FrameType::Index
                    | FrameType::StructuralIndex
            )
        {
            if covered {
                segment.index_content.opaque_frame(Some(kind));
            }
            return Ok(committed);
        }
        match kind {
            FrameType::Keys => {
                let wire = self.graph.frame_wire.len() - 1;
                let position = self.graph.frame_wire[wire].position as u64;
                match segment.keys.prepare(
                    position,
                    segment.registry,
                    frame.field(FrameField::Content),
                    frame.field(FrameField::Storage) == [0x81, 1],
                    &verified_payload(checked.frame.payload.state)?,
                    self.sealing.unwrap_or(&super::sealing::NO_KEYS),
                ) {
                    Ok(key) => segment.pending_keys = Some(PendingKeyTable { offset, wire, key }),
                    Err(super::sealing::TableError::Wire(error)) => {
                        self.graph.left_out += 1;
                        self.graph
                            .retain_content_failure(offset, ReadFailure::Wire(error))?;
                    }
                    Err(super::sealing::TableError::Allocation(error)) => return Err(error.into()),
                }
            }
            FrameType::Sealed => {
                self.observe_sealed(frame, checked, offset, position, authenticates, segment)?;
            }
            FrameType::Parity => {
                let check = checked.parity.take().ok_or(ReadFailure::MissingContent)?;
                if let Some(span) = check.stream_profile_span(&frame) {
                    segment.parity.profile_parity(span);
                }
                segment.parity.observe(
                    offset,
                    offset + frame.start(FrameField::Identifier),
                    check,
                )?;
            }
            FrameType::Terms => {
                let ids = checked.terms.as_ref().map(|terms| (terms.start, terms.end));
                let marks =
                    self.observe_terms_frame(&mut checked, offset, segment, position, false)?;
                if segment.registry.get() >= super::snapshot::transport::REGISTRY.get()
                    && let Some((start, end)) = ids
                    && let (Ok(first), Ok(count)) =
                        (u64::try_from(start), u64::try_from(end - start))
                {
                    segment.summary_store.retain_source(
                        position,
                        super::summary::Source::Terms {
                            first,
                            count,
                            marks,
                        },
                    )?;
                }
            }
            FrameType::Quads
            | FrameType::ReifierBindings
            | FrameType::Annotations
            | FrameType::EmptyGraphs => {
                self.observe_rows(checked, Some(frame), (offset, position), segment)?;
            }
            FrameType::Bindings | FrameType::Suppress => {
                let bytes = verified_payload(checked.frame.payload.state)?;
                let observed = self.observe_reference_frame(
                    kind,
                    frame.read_field(FrameField::Content),
                    &bytes,
                    offset,
                    segment,
                );
                if observed.is_ok() {
                    Self::retain_reference_source(kind, &bytes, position, segment)?;
                    if let Some(origins) = &mut self.reference_claims.origins {
                        let frames = if kind == FrameType::Bindings {
                            &mut origins.binding_frames
                        } else {
                            &mut origins.suppression_frames
                        };
                        super::fields::push(frames, ((segment.file_ordinal, position), offset))?;
                    }
                }
                match observed {
                    Ok(()) if kind == FrameType::Suppress => {
                        segment
                            .authentication
                            .count_folded_suppression(authenticates);
                    }
                    Err(
                        failure @ (ReadFailure::Wire(_)
                        | ReadFailure::Content(ContentError::Malformed(_))),
                    ) => {
                        segment.index_content.opaque_frame(Some(kind));
                        self.graph.left_out += 1;
                        self.graph.retain_content_failure(offset, failure)?;
                    }
                    observed => observed?,
                }
            }
            FrameType::Blob
            | FrameType::Chunk
            | FrameType::Recipe
            | FrameType::Value
            | FrameType::External
            | FrameType::Pack => {
                let bytes = verified_payload(checked.frame.payload.state)?;
                let declarations = (segment.registry.get()
                    >= super::snapshot::transport::REGISTRY.get())
                .then(|| {
                    blob::blob_declarations(
                        kind,
                        frame.read_field(FrameField::Content),
                        &bytes,
                        segment.registry,
                    )
                })
                .flatten();
                let result = self.observe_blob_frame(
                    kind,
                    frame.read_field(FrameField::Content),
                    bytes,
                    (offset, position),
                    segment,
                );
                match result {
                    Err(failure @ ReadFailure::Wire(_)) => {
                        segment.index_content.opaque_frame(Some(kind));
                        self.graph.left_out += 1;
                        self.graph.retain_content_failure(offset, failure)?;
                    }
                    result => {
                        result?;
                        if let Some(names) = declarations
                            .filter(|names| kind == FrameType::Pack || !names.is_empty())
                        {
                            segment
                                .summary_store
                                .retain_source(position, super::summary::Source::Blobs(names))?;
                        }
                    }
                }
            }
            FrameType::Snapshot => {}
            FrameType::Summary | FrameType::StringIndex | FrameType::SourceIndex => {
                let payload = verified_payload(checked.frame.payload.state)?;
                match frame.index_error(
                    kind,
                    &payload,
                    position,
                    segment.registry,
                    &mut segment.summaries,
                ) {
                    None if kind == FrameType::SourceIndex => {
                        self.compare_source_index(
                            &frame,
                            &payload,
                            (offset, position, checked.frame.link.effective_identifier),
                            segment,
                        )?;
                    }
                    None if kind == FrameType::StringIndex => {
                        // P1 requires plain storage here, so the verified
                        // payload is the byte string in the original frame.
                        self.compare_string_index(
                            frame.read_field(FrameField::Content),
                            frame.read_field(FrameField::Payload).bytes()?,
                            (offset, position, checked.frame.link.effective_identifier),
                            segment,
                        )?;
                    }
                    None => self.compare_summary(
                        frame,
                        payload,
                        (offset, position),
                        checked.frame.link.effective_identifier,
                        segment,
                    )?,
                    Some(failure @ ReadFailure::Content(_)) => return Err(failure),
                    Some(failure) => {
                        segment.index_content.opaque_frame(Some(kind));
                        self.graph.left_out += 1;
                        self.graph.retain_content_failure(offset, failure)?;
                    }
                }
            }
            FrameType::StatePage | FrameType::Executable => {
                let payload = verified_payload(checked.frame.payload.state)?;
                match frame.working_state_error(kind, &payload, segment.registry) {
                    None => {
                        if kind == FrameType::Executable
                            && let Some(operations) = &mut self.graph.operations
                            && let Some(identifier) = checked.frame.link.effective_identifier
                        {
                            operations.record(segment.file_ordinal, offset, identifier, payload)?;
                        }
                    }
                    Some(failure @ ReadFailure::Content(_)) => return Err(failure),
                    Some(failure) => {
                        segment.index_content.opaque_frame(Some(kind));
                        self.graph.left_out += 1;
                        self.graph.retain_content_failure(offset, failure)?;
                    }
                }
            }
            FrameType::Certification => {
                let payload = verified_payload(checked.frame.payload.state)?;
                match super::certification::admission::check_carrier(
                    self.bytes,
                    (offset, frame.bytes().len()),
                    segment.parity.opener_extent(),
                    &payload,
                    (
                        segment.registry,
                        self.source_failure.is_none(),
                        self.item_limit.saturating_sub(items_through),
                        self.item_nesting_depth,
                    ),
                ) {
                    Ok(()) => {}
                    Err(ContentError::Malformed(error)) => {
                        segment.index_content.opaque_frame(Some(kind));
                        self.graph.left_out += 1;
                        self.graph
                            .retain_content_failure(offset, ReadFailure::Wire(error))?;
                    }
                    Err(error) => return Err(ReadFailure::Content(error)),
                }
            }
            FrameType::Commit if checked.commit.is_some() => {
                return Ok(committed);
            }
            FrameType::Commit => return Err(ReadFailure::Commit),
            FrameType::Index | FrameType::StructuralIndex if forbidden_index => {
                segment.index_storage.closing_index(offset);
                super::fields::push(
                    &mut self.graph.frame_failures,
                    ReadError {
                        offset,
                        failure: super::sealing::FORBIDDEN_INDEX.into(),
                    },
                )?;
            }
            FrameType::Index | FrameType::StructuralIndex => {
                segment.index_storage.closing_index(offset);
                let prefix = if let Some(prefix) = checked.index.take() {
                    prefix.map_err(ReadFailure::Content)
                } else {
                    match admit_checked(checked.frame) {
                        Err(error) => Err(error),
                        Ok(_) => return Err(ReadFailure::MissingContent),
                    }
                };
                super::fields::push(
                    &mut self.graph.index_checks,
                    GraphIndexCheck {
                        offset,
                        prefix,
                        fold_claims: checked.index_fold,
                        declared_digest: checked.index_declared_digest,
                    },
                )?;
            }
        }
        Ok(false)
    }

    fn observe_terms_frame(
        &mut self,
        checked: &mut SegmentFrame<'_>,
        offset: usize,
        segment: &mut Segment<'_>,
        position: u64,
        sealed: bool,
    ) -> Result<Vec<(u64, super::summary::Mark)>, ReadFailure> {
        let reservation = checked.terms.as_mut().ok_or(ReadFailure::MissingContent)?;
        let decoded = match reservation.content.take() {
            Some(Err(error)) => Err(error),
            content => {
                reservation.content = content;
                segment
                    .verifier
                    .decode_terms(checked, &mut self.formed)
                    .ok_or(ReadFailure::MissingContent)?
            }
        };
        let (terms, failure) = match decoded {
            Ok(terms) => (Some(terms), None),
            Err(error @ (ContentError::Malformed(_) | ContentError::FormedCapacity(_))) => {
                (None, Some(ReadFailure::Content(error)))
            }
            Err(error) => return Err(ReadFailure::Content(error)),
        };
        let reservation = checked.terms.as_ref().ok_or(ReadFailure::MissingContent)?;
        let marks = match (&terms, u64::try_from(reservation.start)) {
            (Some(decoded), Ok(first))
                if segment.registry.get() >= super::snapshot::transport::REGISTRY.get() =>
            {
                super::summary::term_marks(first, &decoded.terms)?
            }
            _ => Vec::new(),
        };
        let decoded_count = terms.as_ref().map(|frame| frame.terms.len());
        let record_labels = terms.is_some() && self.stop_after_segment && segment.canonical_claim;
        if let Some(decoded) = &terms
            && self.source_failure.is_none()
        {
            segment.labelling.terms(reservation, decoded)?;
        }
        let findings = segment
            .dictionary
            .observe_terms(&mut self.graph.rdf, reservation, terms, &self.values)
            .map_err(ReadFailure::Fold)?;
        if let Some(frames) = self.graph.definition_frames.as_mut()
            && let Some(count) = decoded_count
        {
            frames.capture(
                segment,
                position,
                sealed,
                reservation,
                count,
                &self.graph.rdf,
            )?;
        }
        if record_labels {
            let mut start = reservation.start;
            for (kind, count) in reservation.runs() {
                let end = start + u128::from(count.get());
                if kind == 3 {
                    for id in start..end {
                        let id = u64::try_from(id).expect("the checked reservation fits term IDs");
                        if let Some(term) = segment.dictionary.readable_term(id) {
                            super::fields::push(&mut self.graph.canonical_labels, (term, offset))?;
                        }
                    }
                }
                start = end;
            }
        }
        if findings.capacity_refused_value {
            segment.state_run = None;
        }
        if findings.declared_order_violated {
            super::fields::push(&mut self.graph.term_order_violations, offset)?;
            self.graph
                .record_content_finding(offset, FrameRecordFinding::DeclaredOrder)?;
        }
        if let Some(failure) = failure {
            self.graph.left_out += 1;
            self.graph.retain_content_failure(offset, failure)?;
        }
        if self.source_failure.is_none()
            && (findings.ill_formed_term
                || findings.forward_reference
                || findings.position_constraint
                || !findings.missing_values.is_empty())
        {
            self.graph
                .retain_content_failure(offset, ReadFailure::Definitions(findings))?;
        }
        Ok(marks)
    }

    /// Keep the resolved entries of a clear bindings or suppression frame for
    /// the comparison of a later `source_index`.
    fn retain_reference_source(
        kind: FrameType,
        payload: &[u8],
        position: u64,
        segment: &mut Segment<'_>,
    ) -> Result<(), ReadFailure> {
        if segment.registry.get() < super::snapshot::transport::REGISTRY.get() {
            return Ok(());
        }
        if let Some(source) = super::summary::reference_source(
            kind,
            payload,
            segment.registry,
            (&segment.dictionary, None),
        )? {
            segment.summary_store.retain_source(position, source)?;
        }
        Ok(())
    }

    /// The R19 comparison of an admitted `source_index` with the records of
    /// the family and interval it covers.
    fn compare_source_index(
        &mut self,
        frame: &FrameEnvelope<'a>,
        payload: &[u8],
        (offset, position, identifier): (usize, u64, Option<[u8; DIGEST_LENGTH]>),
        segment: &Segment<'a>,
    ) -> Result<(), ReadFailure> {
        let content = frame.read_field(FrameField::Content);
        let Some((family, interval)) = super::summary::source_claim(content) else {
            return Ok(());
        };
        let requested = self
            .graph
            .source_indexes
            .as_ref()
            .and_then(|(families, _)| families.requested(family));
        let mut parents = (requested == Some(super::SourceIndexFamily::Dictionary))
            .then(|| super::summary::ParentCapture::new(self.dictionary_parent_remaining));
        let claim = super::summary::compare_source_index_with_parents(
            &segment.summary_store,
            family,
            interval,
            payload,
            position,
            (&segment.dictionary, &self.graph.rdf, None, segment.registry),
            (&super::stored_reference::NoTargets, parents.as_mut()),
        )?;
        if claim == super::summary::SummaryClaim::Contradicted {
            self.graph
                .record_content_finding(offset, FrameRecordFinding::SourceIndex)?;
        }
        if let (Some((_, sources)), Some(captured_family), Some(identifier)) =
            (&mut self.graph.source_indexes, requested, identifier)
        {
            let bytes = frame.read_field(FrameField::Payload).bytes()?;
            if let Some(entry) = binding_sources::SourceIndexEntry::admitted(
                (segment.file_ordinal, position, identifier),
                captured_family,
                content,
                interval,
                claim,
            ) {
                let verified = (claim == super::summary::SummaryClaim::Verified)
                    .then_some(Cow::Borrowed(bytes));
                let mut evidence = binding_sources::SourceEvidence::new(entry, offset, verified);
                if claim == super::summary::SummaryClaim::Verified
                    && let Some(entries) =
                        parents.and_then(super::summary::ParentCapture::into_entries)
                    && let Some(retained) = dictionary_sources::RetainedParents::capture(
                        entries,
                        (&self.graph.rdf, None),
                        self.dictionary_parent_remaining,
                    )?
                {
                    self.dictionary_parent_remaining -= retained.bytes();
                    evidence.parents = Some(retained);
                }
                super::fields::push(sources, evidence)?;
            }
        }
        Ok(())
    }

    /// The R19 comparison of an admitted summary against the rows it covers.
    fn compare_summary(
        &mut self,
        frame: FrameEnvelope<'a>,
        payload: Cow<'a, [u8]>,
        (offset, position): (usize, u64),
        identifier: Option<[u8; DIGEST_LENGTH]>,
        segment: &mut Segment<'_>,
    ) -> Result<(), ReadFailure> {
        let Some(interval) = super::summary::interval(frame.read_field(FrameField::Content)) else {
            return Ok(());
        };
        let Ok(entries) = super::summary::entries(&payload, segment.registry) else {
            return Ok(());
        };
        let outcome = super::summary::compare(
            &mut segment.summary_store,
            &entries,
            interval,
            position,
            (&segment.dictionary, &self.graph.rdf, None),
            None,
            &super::stored_reference::NoTargets,
        )?;
        for finding in report_frame::summary_findings(outcome.claims()) {
            self.graph.record_content_finding(offset, finding)?;
        }
        let evidence_entries = super::summary::EvidenceEntries::new(
            &entries,
            &payload,
            outcome,
            (&segment.dictionary, &self.graph.rdf, None),
        )?;
        // An admitted summary uses direct storage. A verified owned payload
        // here came from zstd, so retain its exact stored bytes and release the
        // decoded buffer before the next comparison.
        let payload = match payload {
            Cow::Borrowed(bytes) => super::summary::MembershipPayload::Plain(bytes),
            Cow::Owned(decoded) => super::summary::MembershipPayload::Zstd {
                bytes: frame.read_field(FrameField::Payload).bytes()?,
                decoded: decoded.len() as u64,
            },
        };
        let evidence = super::summary::SummaryEvidence::new(
            (segment.file_ordinal, position, offset, identifier),
            interval,
            evidence_entries,
            payload,
        );
        super::fields::push(&mut self.graph.summaries, evidence)?;
        Ok(())
    }

    fn observe_rows(
        &mut self,
        mut checked: SegmentFrame<'_>,
        clear_frame: Option<FrameEnvelope<'_>>,
        (offset, position): (usize, u64),
        segment: &mut Segment<'_>,
    ) -> Result<(), ReadFailure> {
        let decoded = match checked.rows.take() {
            Some(Err(error)) => Err(ReadFailure::Content(error)),
            rows => {
                checked.rows = rows;
                segment
                    .verifier
                    .decode_rows(&checked)
                    .ok_or(ReadFailure::MissingContent)?
                    .map_err(ReadFailure::Content)
            }
        };
        let decoded = match decoded.and_then(|decoded| {
            segment
                .dictionary
                .check_annotations(&self.graph.rdf, &decoded.rows)
                .map_err(|error| match error {
                    FoldError::RepeatedAnnotation => ReadFailure::Content(
                        WireError::new(MalformedReason::UnorderedOrRepeated, 0).into(),
                    ),
                    error => ReadFailure::Fold(error),
                })?;
            Ok(decoded)
        }) {
            Ok(decoded) => decoded,
            Err(failure @ ReadFailure::Content(ContentError::Malformed(_))) => {
                segment.verifier.omit_row_order(&checked);
                segment.index_content.opaque_frame(checked.frame.kind);
                self.graph.left_out += 1;
                self.graph.retain_content_failure(offset, failure)?;
                return Ok(());
            }
            Err(failure) => return Err(failure),
        };
        if let (Some(frame), Some(rows)) = (clear_frame, &mut self.graph.summary_rows) {
            super::fields::push(
                rows,
                summary_read::SummaryRow {
                    segment: segment.file_ordinal,
                    position,
                    offset: offset as u64,
                    count: decoded.rows.len() as u64,
                    kind: checked.frame.kind.ok_or(ReadFailure::MissingContent)?,
                    reference: frame.payload_wire(segment.registry).reference_position(),
                },
            )?;
        }
        if self.source_failure.is_none() {
            segment.labelling.rows_or_entries(decoded.rows.len());
        }
        segment
            .index_content
            .record_rows(decoded.rows.iter().copied(), position)?;
        if decoded.declared_order_violated {
            super::fields::push(&mut self.graph.row_order_violations, offset)?;
            self.graph
                .record_content_finding(offset, FrameRecordFinding::DeclaredOrder)?;
        }
        let scope = segment.dictionary.row_scope();
        let origin = RowOrigin {
            offset,
            segment: segment.file_ordinal,
            position,
            sealed: clear_frame.is_none(),
        };
        let compares_summaries = segment.registry >= super::snapshot::transport::REGISTRY;
        if scope.waits_for_commit() || !segment.pending_rows.is_empty() {
            if compares_summaries {
                let mut rows = Vec::new();
                rows.try_reserve_exact(decoded.rows.len())?;
                rows.extend_from_slice(&decoded.rows);
                segment.summary_store.retain_rows(position, rows, scope)?;
            }
            record_admitted_predicates(
                &segment.dictionary,
                &mut segment.index_content.pending_predicates,
                &decoded.rows,
                scope,
            )?;
            return super::fields::push(
                &mut segment.pending_rows,
                PendingRows {
                    origin,
                    scope,
                    rows: decoded.rows,
                },
            )
            .map_err(ReadFailure::from);
        }
        self.fold_rows(
            &segment.dictionary,
            &mut segment.index_content.predicates,
            &decoded.rows,
            scope,
            origin,
        )?;
        if compares_summaries {
            segment
                .summary_store
                .retain_rows(position, decoded.rows, scope)?;
        }
        Ok(())
    }

    fn observe_signatures(
        &mut self,
        frame: FrameEnvelope<'a>,
        checked: &SegmentFrame<'a>,
        offset: usize,
        ordinary: u64,
        segment: &mut Segment<'a>,
    ) -> Result<bool, ReadFailure> {
        if self.stop_after_segment || frame.transparent() {
            return Ok(false);
        }
        let Some(identifier) = checked.frame.link.effective_identifier else {
            return Ok(false);
        };
        let link_holds = checked.frame.link.state != LinkState::Broken;
        if !link_holds {
            segment
                .authentication
                .begin_run(segment.verifier.ordinary_count());
        }
        if !checked.frame.signatures_valid
            || !self
                .payload
                .admits_content(frame.field(FrameField::Signatures).len() as u64)
        {
            return Ok(false);
        }
        let eligible = checked.frame.frame_type != Some(FrameType::Commit as u64)
            || checked.commit.is_some_and(|commit| commit.valid);
        let (checks, authenticates) = self.signature_inputs.check_records(
            frame.read_field(FrameField::Signatures),
            &SignatureScope {
                registry: segment.registry,
                header: &segment.header_identifier,
                identifier: &identifier,
                ordinary,
                run_start: segment.authentication.run_start,
                link_holds,
                eligible,
            },
            Some(&mut self.cryptographic),
        )?;
        if checks.is_empty() {
            return Ok(false);
        }
        super::fields::push(
            &mut self.graph.signatures,
            FrameSignatures {
                segment: segment.file_ordinal,
                position: segment.parity.item_count(),
                offset,
                checks,
            },
        )?;
        Ok(authenticates)
    }

    fn flush_rows(&mut self, segment: &mut Segment<'_>, committed: bool) -> Result<(), ReadError> {
        segment.index_content.pending_predicates.clear();
        for PendingRows {
            origin,
            scope,
            rows,
        } in segment.pending_rows.drain(..)
        {
            let scope = if committed {
                scope.below_commit()
            } else {
                scope
            };
            self.fold_rows(
                &segment.dictionary,
                &mut segment.index_content.predicates,
                &rows,
                scope,
                origin,
            )
            .map_err(|failure| ReadError {
                offset: origin.offset,
                failure,
            })?;
        }
        Ok(())
    }

    fn fold_rows(
        &mut self,
        dictionary: &SegmentDictionary,
        predicates: &mut PredicateCounts,
        rows: &[Row],
        scope: RowScope,
        origin: RowOrigin,
    ) -> Result<(), ReadFailure> {
        if self.source_failure.is_some() {
            // The structural index still compares the prefix. Admit row
            // predicates for it without constructing the file RDF lines.
            return record_admitted_predicates(dictionary, predicates, rows, scope);
        }
        let captured = &mut self.graph.statement_rows;
        let findings = dictionary
            .fold_scoped_rows(&mut self.graph.rdf, rows, scope, |ordinal, row, line| {
                if let Row::Quad([_, predicate, _], _) = row {
                    predicates.record(predicate)?;
                }
                if let Some(captured) = captured {
                    captured.push(StatementOccurrence {
                        segment: origin.segment,
                        location: [origin.position, ordinal as u64],
                        sealed: origin.sealed,
                        line,
                        hidden: false,
                    })?;
                }
                Ok(())
            })
            .map_err(ReadFailure::Fold)?;
        if findings.forward_reference || findings.position_constraint || findings.opaque_term {
            self.graph
                .retain_content_failure(origin.offset, ReadFailure::Rows(findings))?;
        }
        if self.graph.rdf.annotation_width_exceeded() {
            self.graph
                .annotation_width_offset
                .get_or_insert(origin.offset);
        }
        Ok(())
    }
}

fn record_admitted_predicates(
    dictionary: &SegmentDictionary,
    predicates: &mut PredicateCounts,
    rows: &[Row],
    scope: RowScope,
) -> Result<(), ReadFailure> {
    for &row in rows {
        if let Row::Quad([_, predicate, _], _) = row
            && matches!(
                dictionary.resolve_scoped_row(row, scope),
                super::rdf::RowDisposition::Accepted(_)
            )
        {
            predicates.record(predicate)?;
        }
    }
    Ok(())
}

fn verified_payload(state: PayloadState<'_>) -> Result<Cow<'_, [u8]>, ReadFailure> {
    match state {
        PayloadState::Verified(bytes) => Ok(bytes),
        state => Err(payload_failure(state)),
    }
}

fn payload_failure(state: PayloadState<'_>) -> ReadFailure {
    match state {
        PayloadState::Damaged(damage) => ReadFailure::PayloadDamage(damage),
        PayloadState::Unchecked(reason) => ReadFailure::PayloadRefusal(reason),
        PayloadState::Verified(_) => ReadFailure::MissingContent,
    }
}

impl From<WireError> for ReadFailure {
    fn from(error: WireError) -> Self {
        Self::Wire(error)
    }
}

impl From<std::collections::TryReserveError> for ReadFailure {
    fn from(error: std::collections::TryReserveError) -> Self {
        Self::Fold(error.into())
    }
}

fn admit_checked(checked: FrameCheck<'_>) -> Result<FrameCheck<'_>, ReadFailure> {
    if let Some(error) = checked.malformed {
        return Err(ReadFailure::Wire(error));
    }
    if checked.link.state == LinkState::Broken {
        return Err(ReadFailure::BrokenLink);
    }
    if !matches!(checked.payload.state, PayloadState::Verified(_)) {
        return Err(payload_failure(checked.payload.state));
    }
    Ok(checked)
}

fn decode_opener(opener: Item<'_>) -> Result<Header<'_>, ReadFailure> {
    let kind = opener
        .classify(NonZeroU64::MIN)
        .map_err(ReadFailure::Classification)?;
    match kind {
        ItemKind::Header => Header::decode(opener).map_err(ReadFailure::Wire),
        ItemKind::Resync => Header::decode_resync(opener).map_err(ReadFailure::Wire),
        _ => Err(ReadFailure::Item(kind)),
    }
}

fn segment_from_header(
    header: Header<'_>,
    identifier: [u8; DIGEST_LENGTH],
    extent: Range<usize>,
    file_ordinal: u64,
) -> Result<Segment<'_>, ReadFailure> {
    let registry = header.registry_version();
    Ok(Segment {
        seal_layout: sealing::ClearIndexes::new(header.canonical().map(|_| extent.start)),
        keys: super::sealing::KeyTable::default(),
        members: super::sealing::MemberHistory::default(),
        opening_pack: None,
        pending_keys: None,
        registry,
        canonical_claim: header
            .canonical()
            .is_some_and(|form| form.get() == u64::from(super::CanonicalForm::V1 as u8)),
        ordinal: header.lineage().map(|lineage| lineage.ordinal.get()),
        verifier: SegmentVerifier::new(identifier, registry),
        dictionary: SegmentDictionary::new(file_ordinal),
        file_ordinal,
        header_identifier: identifier,
        authentication: AuthenticationProgress::new(identifier),
        durability: SegmentDurability {
            segment: file_ordinal,
            committed_frames: 0,
            uncommitted_tail: None,
        },
        end: FileEnd::NoCommit,
        units: FastMap::default(),
        sealed_only_units: crate::FastSet::default(),
        refused_state_recipes: Vec::new(),
        unit_usage: UnitUsage::default(),
        index_storage: StorageIndex::default(),
        snapshot: super::snapshot::ObservedClose::default(),
        index_content: IndexContent::default(),
        summaries: super::summary::Intervals::default(),
        summary_store: super::summary::Store::default(),
        pending_rows: Vec::new(),
        references: PendingReferences::default(),
        labelling: LabellingSize::default(),
        state_run: None,
        direct: DirectPayloads::new(registry, 0),
        parity: ParityStream::new(extent, identifier, registry)?,
        stream_cadence: None,
    })
}
