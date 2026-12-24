// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! GTS generation 2 framing, segment verification and RDF graph transport.

mod canonical;
mod fields;
pub mod forward;
mod frame;
mod header;
mod index;
mod item;
mod level_inspection;
mod link;
mod parity;
mod payload;
mod profile;
pub mod proof;
mod range;
mod rdf;
mod read;
mod references;
pub mod roll_set;
mod rows;

pub use references::{
    Binding, FrameLocation, GroundLeaf, GroundNode, GroundTerm, MissingReferent, ReferenceFindings,
    ReferenceFold, ReferenceLocation, Referent, ResolvedLeaf, ResolvedReferent, StateLocation,
    Suppression, SuppressionClaim, SuppressionKind, SuppressionUnmatched, VisibleFold,
};
pub mod certification;
pub mod sealing;
pub mod secure;
mod segment;
mod signature;
pub mod snapshot;
mod sparse;
pub mod state;
mod stored_reference;
mod summary;
mod terms;
mod working;
mod writer;
pub use writer::{Audience, PrivatePack, RecipientWriter, SealedWriteError, WrapRecipient};
pub(crate) use writer::{CANONICAL_LEVEL, ConstructedCanonical};

pub use canonical::{
    CanonicalDifference, CanonicalDifferenceReason, CanonicalLabellingCheck,
    CanonicalLabellingDifference, CanonicalLabellingUnchecked, CanonicalStorageCheck,
    CanonicalStructureCheck, CanonicalStructureDifference, ClosingIndexLabelling, ContentLabelling,
    ContentLabellingRefusal, ReadContentLabelling, ReadLabellingError, SegmentCanonicalCheck,
    SegmentContentLabelling,
};
pub use fields::WireError;
pub use frame::{FrameCheck, FrameEnvelope, FrameField, FrameType, UnknownFrameType};
pub use header::{
    CanonicalForm, Header, Lineage, Profile, ResyncCandidate, ResyncDiagnostic, ResyncRefusal,
    ResyncScan, inspect_resync_diagnostics, write_header,
};
pub use index::{IndexPrefixCheck, IndexStorageFinding, IndexStorageItem, IndexStorageProblem};
pub use item::{Generation, Item, ItemKind, names_second_generation};
pub use link::{LinkCheck, LinkState};
pub use parity::{
    ParityCheck, ParityFinding, ParityFindingKind, ParityMismatches, ParityPatch,
    ParityRepairFailure, ParitySolution, ParitySolveError, ParitySpanLength, ParityTable,
};
pub use payload::{
    PayloadBudget, PayloadCapacity, PayloadCheck, PayloadDamage, PayloadRefusal,
    PayloadResourceError, PayloadState, StoredState,
};
pub use profile::files::{extraction, publication};
pub use profile::{
    ContainerCheck, ContainerListing, DistributionCheck, EvidenceCheck, FileKind, FilePermission,
    FilesCheck, FilesEntry, ProfileCapability, ProfileCheck, ProfileViolation, RollSetCheck,
    StreamCheck, WHOLE_PROFILE_CAPABILITIES,
};
pub use range::{CommitCheck, CommitClaim, Range, RangeFull};
pub use rdf::{
    ByReferenceForm, ByReferenceTerm, DefinitionFindings, FoldError, Line, LiteralDirection,
    LiteralValue, RdfFold, RowDisposition, RowFindings, SegmentDictionary, Term, TermId, ValueName,
    ValueStore,
};
pub use read::adjacency_sources::{AdjacencySourceProbe, AdjacencySourceRead};
pub use read::binding_sources::{
    BindingSourceIndex, BindingSourcePlan, BindingSourceProbe, BindingSourceRead, SourceDecision,
    SourceIndexEntry, SourceIndexRead, SourcePlan,
};
pub use read::dictionary_sources::{DictionarySourceProbe, DictionarySourceRead};
pub use read::source_selection::{
    SourceIndexRequest, SourceProbeError, SourceSelection, SourceSelectionProbe, SourceTermProbe,
    select_source_index,
};
pub use read::source_terms::{SourceQueryTerms, SourceTermsError};
pub use read::statement_sources::{
    StatementComponent, StatementSourceProbe, StatementSourceRead, TripleComponent,
};
pub use read::summary_read::{SummaryGraphQuery, SummaryGraphScan, SummaryRead, SummaryScanError};
pub use read::suppression_sources::SuppressionSourceRead;
pub use read::typed_value_sources::TypedValueSourceRead;
pub use read::{
    AttachmentRead, AttachmentStatus, BindingCoverage, BindingQuery, BindingSelection, BlobEntry,
    BudgetResource, BundleCheck, BundleWriteProblem, DefinitionOccurrence, DefinitionQuery,
    DefinitionSelection, DetectionCapacity, ExternalBlob, FileEnd, FileFinding, FrameRecordFinding,
    FrameRecordParts, FrameSignatures, FrameWireFindings, FrameWireResult, FramingDamage,
    GraphIndexCheck, ItemRefusal, LineageFinding, MarkLimits, NestedBundleRead, OpenedFile,
    OrderedContent, ParityRecovery, PayloadDamageReason, PayloadOutcome, PayloadUnchecked,
    ProfileNotChecked, RdfGraph, ReadCapacity, ReadError, ReadFailure, ReadGraph,
    ReadLabellingLimits, ReadLimits, ReadStop, ReadStopped, ReadWork, RebuildResult, RebuildState,
    RecoveryRefusal, ResyncOpener, ResyncPast, ResyncReach, Resynchronization, SegmentDurability,
    SegmentExtent, SkippedSegment, SourceReadFailure, SourceRestriction, StageTag, StateFold,
    StoppedChild, SubstringCoverage, SubstringDecision, SubstringPlan, SubstringPlanBatchError,
    SubstringProbe, SubstringSearch, SubstringTarget, SubstringVisit, UncommittedTail,
    UnopenedFile, UnprotectedTail, UnreferencedUnit, VerifiedBlob, Visibility, WholeFileRead,
    WholeSubstringRead, detect_generation_with_capacity, read, read_core_with_dispatch,
    read_core_with_failed_source, read_core_with_file_outcome, read_profile_with_dispatch,
    read_second_only_with_file_outcome, read_second_profile, read_v2_with_failed_source,
    read_with_file_outcome, read_with_inputs, read_with_limits,
    read_with_limits_and_signature_inputs, read_with_signature_inputs,
};
pub(crate) use read::{ConversionRead, ReportError, observe as observe_work};
pub use read::{
    StatementMatches, StatementOccurrence, StatementPattern, StatementQuery, StatementQueryRead,
    StatementRestriction, StatementTest,
};
pub use rows::{DecodedRows, Row, RowHeader, RowOrder};
pub use segment::{SegmentCheckError, SegmentFrame, SegmentVerifier};
pub use signature::{
    Authenticity, HeldKey, SegmentAuthentication, SignatureCheck, SignatureInputs,
    SignatureInvalid, SignatureStatus, SignatureUnverified,
};
pub use sparse::{
    RangeAnswer, RangeContent, RangeGraph, RangeQuery, RangeReadError, RangeReason, RangeRow,
    RangeScope, RangeTarget, RangeTerm, RangeUnit, read_range, read_range_with_limits,
};
pub use summary::{
    MembershipFilter, SummaryClaim, SummaryEvidence, SummaryPlan, SummarySelection, SummaryTest,
    TermKey, TermKeyForm, UnitFilter, UnitFilterError, binding_referent_key, binding_term_key,
    blob_declaration_key, select_summaries, unit_keys,
};
pub use terms::{
    ContentError, DecodedTerms, FormedBudget, LiteralForm, TermDefinition, TermOrder,
    TermReservation, TermText, TermsHeader, TypedValue, ValueReference,
};
pub use writer::{
    AppendOutcome, BlobIndex, BlobIndexes, BlobSegmentOptions, CanonicalBlob, CheckedAppend,
    CheckedAppendError, CoSignError, Compaction, CompactionOutcome, CompactionStop,
    CompositeSigning, CompressionLevelError, ContainerBlob, ContainerExportCommits,
    ContainerWriteError, DedicatedAppend, DisplacedAppend, FilesAppendError, FilesBlob,
    FilesWriteProblem, FilterLayout, FrameCompression, FramePosition, LiveLine, LiveTerm,
    Membership, OrphanClose, OrphanCloseError, PackMember, PackWritten, PayloadReuse, PostingGroup,
    ReuseCounters, ReuseRetained, SegmentSummary, SegmentWriteError, SegmentWriter,
    SignatureWriteError, SourceIndex, SourceIndexFamily, StringIndex, SummaryBound, SummaryLaw,
    TermHandle, TermTableBound, ValueRange, append_checked, append_checked_with,
    append_container_export, append_cosigned_commit, append_cosigned_commit_with_inputs,
    append_cosigned_commit_with_mode, append_dedicated_checked, append_files_segment, close_orphan,
    compact, compact_segment, compact_with, rdf_segment_bytes, write_canonical_segment,
    write_indexed_blob_segment, write_indexed_rdf_segment, write_live_indexed_rdf_segment,
    write_rdf_segment,
};

/// The reason a wire value violates the GTS v2 grammar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum MalformedReason {
    /// A head is long or indefinite.
    NotDeterministic,
    /// An item has a different CBOR type or its text is invalid UTF-8.
    WrongType,
    /// A record or byte string has an inadmissible length.
    WrongLength,
    /// An integer lies outside the field's range.
    OutOfRange,
    /// An enumeration value is unregistered.
    UnregisteredValue,
    /// The individually typed fields are incompatible.
    ForbiddenCombination,
    /// The compressed payload does not begin with its required codec header.
    CodecConstraint,
    /// Adjacent elements are out of order or equal.
    UnorderedOrRepeated,
    /// The sealed record does not have the required zero padding.
    Padding,
    /// A declared count or extent differs from the values it describes.
    InconsistentCounts,
    /// A sealed frame claims another ordinary-frame ordinal.
    SealedOrdinal,
}

/// The typed generation field of a GTS v2 opener.
pub const GENERATION: u64 = 2;
const HEADER_KIND: u64 = 1;
const FRAME_KIND: u64 = 2;
const FRAME_FIELDS: usize = 11;
const RESYNC_KIND: u64 = 5;
const REGISTRY_VERSION: u64 = 3;
/// The registry version every reader holds, which the framing test judges
/// by (P1 6.7).
const VERSION_ONE: u64 = 1;
/// The deepest item a reader of registry three or later decodes: an item at
/// depth `NESTING_LIMIT + 1` in any root is refused for its depth (P1 §6.3a).
const NESTING_LIMIT: usize = 1024;
const BLAKE3_256: u64 = 1;
const DIGEST_LENGTH: usize = 32;
const RESYNC_MAX_BYTES: usize = 4096;
