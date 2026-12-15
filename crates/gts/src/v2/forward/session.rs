// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use core::num::NonZeroU64;
use std::sync::Arc;

use purrdf_hash::blake3::RecordHasher;
use purrdf_lex::{allocation::try_boxed, cbor::DecodeErrorKind};

use crate::model::Graph;
use crate::reader::{self, GtsReadLimitError, GtsReadLimits, ReadOptions};
use crate::v2::parity::{
    ParityHistory, ParityPayload,
    forward::{SpanHistory, UnprotectedTail},
    ordinary_item_passes,
};
use crate::v2::profile::{Cadence, ParityCadence, is_stream};
use crate::v2::rdf::UNIT_CONTEXT;
use crate::v2::read::{VisibilityProgress, past_outcome};
use crate::v2::signature::{AuthenticationProgress, SignatureScope};
use crate::v2::{
    CommitCheck, DIGEST_LENGTH, FileEnd, FormedBudget, FrameEnvelope, FrameField, FrameType,
    Generation, Header, Item, ItemKind, LinkCheck, LinkState, MalformedReason, ParityCheck,
    ParityFindingKind, PayloadBudget, PayloadOutcome, PayloadState, ProfileViolation, ReadCapacity,
    ReadFailure, ResyncPast, ResyncReach, SegmentAuthentication, SignatureCheck, SignatureInputs,
    StoredState, StreamCheck, UnknownFrameType, Visibility, WireError,
};

use super::arrival::{Arrival, ArrivalFinality, ArrivalKind, ArrivalStatus};
use super::chain::{AdjacentLinks, Chain};
use super::content::{Content, ContentChecks, Input, Value};
use super::dictionary::Values;
use super::index::{self, Claim, PrefixClaim};
use super::offsets::Lengths;
use super::payload::{DecodeErrors, PendingPayload};
use super::prefix::KeptPrefix;
use super::recovery::{CompleteRun, Recovered, RunDecision, ScanError, Scanner};
use super::result::{
    ContentFinding, FrameChecks, FrameFindings, FrameFold, FrameFoldChange, FrameFoldResult,
    Observation, OpaqueReason, PayloadVerdict, PointChanges, RecoveryFinding, ResultCursor,
};
use super::sealing::{self, Seals};
use super::storage::{Finding as StorageFinding, Storage};
use super::wire::{FrameCapture, InputItem, InputStep, Predecessors};
use super::{
    ItemFinding, OpenerState, SegmentOpener, SegmentProgress, SegmentRecoveryRefusal,
    UncommittedFrameTail,
};

mod dispatch_report;
use crate::v2::sealing::{InnerKind, NO_KEYS, OpeningCounts, SealingInputs};

type Digest = [u8; DIGEST_LENGTH];

/// Arrival, frame, and finding notifications produced while feeding bytes.
#[derive(Debug)]
#[non_exhaustive]
pub enum Event<'a> {
    /// A live stream profile finding that no longer depends on future items.
    Profile(ProfileViolation),
    /// Settled sealing evidence at a key declaration, its first use, or earlier clear indexes.
    Sealing(super::SealNotice),
    /// A segment begins with the reported opener state and findings.
    Opener(SegmentOpener),
    /// Final durability and coverage of a readable segment before the next opener.
    SegmentClosed(SegmentProgress),
    /// Native placement of a settled malformed or unknown item.
    ItemFinding(ItemFinding),
    /// Placement of a settled recovery charge refusal in a preceding segment.
    SegmentRecoveryRefusal(SegmentRecoveryRefusal),
    /// An ordinary frame awaits a link witness.
    Provisional {
        /// File-relative segment ordinal.
        segment: u64,
        /// Item position within the segment.
        position: u64,
        /// Frame link verification result.
        link: LinkCheck,
    },
    /// Independent checks of a settled frame.
    Frame {
        /// File-relative segment ordinal.
        segment: u64,
        /// Item position within the segment.
        position: u64,
        /// File-relative or record-relative byte offset, according to the finding.
        offset: u64,
        /// Number of encoded bytes covered by this record.
        length: u64,
        /// Frame type code, when readable.
        frame_type: Option<u64>,
        /// Independent decoded payload verdict.
        payload: PayloadOutcome,
        /// Frame link verification result.
        link: LinkCheck,
        /// Commit count and root verification, when applicable.
        commit: Option<CommitCheck>,
        /// Unrecognized type and its criticality, when present.
        unknown_type: Option<UnknownFrameType>,
        /// Whether an earlier critical frame stopped the segment fold.
        stopped: bool,
        /// Compressed stored-byte verdict, when applicable.
        stored: Option<StoredState>,
    },
    /// Admission findings for decoded frame content.
    Content {
        /// File-relative segment ordinal.
        segment: u64,
        /// Item position within the segment.
        position: u64,
        /// Independent verification or admission results.
        checks: ContentChecks,
    },
    /// Final fold verdict and frame findings.
    Fold(FrameFoldResult),
    /// Decoded content or its record violates the grammar.
    MalformedContent {
        /// File-relative segment ordinal.
        segment: u64,
        /// Item position within the segment.
        position: u64,
        /// Exact wire violation.
        cause: WireError,
    },
    /// A newer registry value occurs in decoded content.
    UnknownContent {
        /// File-relative segment ordinal.
        segment: u64,
        /// Item position within the segment.
        position: u64,
        /// Kind of record or unrecognized value.
        kind: UnknownFrameType,
        /// File-relative or record-relative byte offset, according to the finding.
        offset: usize,
    },
    /// The formed-byte budget refused a terms frame.
    FormedCapacity {
        /// File-relative segment ordinal.
        segment: u64,
        /// Item position within the segment.
        position: u64,
        /// Requested aggregate byte total.
        requested_total: u64,
    },
    /// Signature verification and coverage.
    Signatures {
        /// File-relative segment ordinal.
        segment: u64,
        /// Item position within the segment.
        position: u64,
        /// Independent verification or admission results.
        checks: &'a [SignatureCheck],
    },
    /// A parity check finding.
    Parity {
        /// File-relative segment ordinal.
        segment: u64,
        /// Item position within the segment.
        position: u64,
        /// The reported finding.
        finding: ParityFindingKind,
    },
    /// A closed segment has bytes beyond the last used parity span.
    UnprotectedTail {
        /// File-relative segment ordinal.
        segment: u64,
        /// The unprotected tail of the segment.
        tail: UnprotectedTail,
    },
    /// The final uncommitted frame tail of a segment ended by a later opener.
    UncommittedTail {
        /// File-relative segment ordinal.
        segment: u64,
        /// Position and count of the segment's uncommitted frames.
        tail: UncommittedFrameTail,
    },
    /// A closing-hint finding.
    Storage {
        /// File-relative segment ordinal.
        segment: u64,
        /// The reported finding.
        finding: StorageFinding,
    },
    /// A scanned opener resumes the framing walk.
    Recovered {
        /// Start of the failed framing region.
        damaged_start: u64,
        /// File-relative offset of the recovered opener.
        opener: u64,
    },
    /// The decoded budget refused a recovery candidate.
    RecoveryCapacity {
        /// File-relative or record-relative byte offset, according to the finding.
        offset: u64,
        /// Requested count when a capacity was exceeded.
        count: u64,
    },
    /// An item failed classification.
    Opaque {
        /// File-relative segment ordinal.
        segment: u64,
        /// Item position within the segment.
        position: u64,
        /// File-relative or record-relative byte offset, according to the finding.
        offset: u64,
        /// Why the item or frame was omitted.
        reason: MalformedReason,
    },
    /// A newer item kind is not understood.
    UnknownItem {
        /// File-relative segment ordinal.
        segment: u64,
        /// Item position within the segment.
        position: u64,
        /// File-relative or record-relative byte offset, according to the finding.
        offset: u64,
        /// Numeric item or enumeration code.
        code: u64,
    },
    /// An immutable arrival item and its borrowed value.
    Arrival(Arrival, Value<'a>),
    /// Arrival of an ordinary frame identifier.
    Identifier(Arrival, Digest),
    /// A native publication verified at this immutable prefix.
    SnapshotPublication {
        /// File-relative segment ordinal.
        segment: u64,
        /// First byte after its locator.
        end: u64,
        /// Checked catalog, reusable against the same immutable representation.
        catalog: crate::v2::snapshot::SnapshotCatalog,
    },
    /// A checked index claim differs from the observed prefix.
    IndexMismatch {
        /// File-relative segment ordinal.
        segment: u64,
        /// Item position within the segment.
        position: u64,
        /// The index claim that failed comparison.
        claim: PrefixClaim,
    },
    /// An index claim delivered without a forward comparison.
    IndexClaim(Arrival, Claim, &'a [u8]),
}

/// Incremental reader for a GTS byte stream.
///
/// A `Stream` is at most 16 KiB inline: the per-frame capture, the open
/// segment and the recovery run are held behind boxes, so a consumer may keep
/// a stream by value in its own types and futures. The two record hashers and
/// the previous item's state account for the rest and are not boxed, because
/// they are touched for every item. A test holds the bound, and growth past it
/// is a deliberate change.
#[derive(Debug)]
pub struct Stream<'keys> {
    input: InputItem,
    origin: u64,
    replays: Vec<Replay>,
    fresh: Vec<Replay>,
    limits: ReadCapacity,
    observed: u64,
    left_out: u64,
    segment: Option<Box<Segment>>,
    earlier: Earlier,
    next_ordinal: u64,
    skipped_items: Option<u64>,
    skipped_registry: Option<NonZeroU64>,
    pending: Option<PendingFrame>,
    span_in_flight: Option<u64>,
    context: Context<'keys>,
    stop: Option<Tail>,
    feed_failed: bool,
    lost: Option<Box<LostRun>>,
    complete_loss: Option<CompleteLoss>,
    last_scanned_end: u64,
    previous: Option<KeptItem>,
    legacy: Option<LegacyInput>,
    retain_legacy: bool,
    dispatch_rejection: Option<DispatchRejection>,
    dispatch_stopped: bool,
    initial_recovery_refusal: Option<(u64, u64)>,
    past: RecordHasher,
    item_past: RecordHasher,
}

#[derive(Clone, Copy, Debug)]
enum DispatchRejection {
    Foreign(u64),
    Unsupported(u64),
}

/// Once the first item selects generation one, its native input limit applies.
#[derive(Debug)]
enum LegacyInput {
    Retained(Vec<u8>),
    OriginalRequired(u64),
}

impl LegacyInput {
    const fn len(&self) -> u64 {
        match self {
            Self::Retained(bytes) => bytes.len() as u64,
            Self::OriginalRequired(length) => *length,
        }
    }

    fn append(&mut self, bytes: &[u8]) -> Result<(), ReadFailure> {
        let needed = self.len().saturating_add(bytes.len() as u64);
        if let Self::Retained(retained) = self
            && needed <= GtsReadLimits::DEFAULT.encoded_input_bytes as u64
        {
            retained.try_reserve(bytes.len())?;
            retained.extend_from_slice(bytes);
        } else {
            *self = Self::OriginalRequired(needed);
        }
        Ok(())
    }

    fn bytes<'a>(&'a self, original: &'a [u8]) -> Result<&'a [u8], ReadFailure> {
        let limits = GtsReadLimits::DEFAULT;
        let required = usize::try_from(self.len()).unwrap_or(usize::MAX);
        if self.len() > limits.encoded_input_bytes as u64 {
            return Err(ReadFailure::FirstGenerationCapacity(
                GtsReadLimitError::input(required, limits),
            ));
        }
        match self {
            Self::Retained(bytes) => Ok(bytes),
            Self::OriginalRequired(_) => {
                original
                    .get(..required)
                    .ok_or(ReadFailure::FirstGenerationInput {
                        required,
                        available: original.len(),
                    })
            }
        }
    }
}

/// Location and past-check evidence of a resynchronization opener.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Resynchronization {
    /// Absolute offset declared by the resynchronization opener.
    pub declared_offset: u64,
    /// How the opener was reached.
    pub reach: ResyncReach,
    /// Verification result of the declared past digest.
    pub past: ResyncPast,
}

impl Resynchronization {
    /// `hashed_from_start` states that `hash` covers the file from offset
    /// zero. A stream started at a later boundary has not hashed the prefix a
    /// declared past digest covers, so that digest is not checked.
    fn read(
        header: Header<'_>,
        offset: u64,
        reach: ResyncReach,
        (hash, hashed_from_start): (&RecordHasher, bool),
        limit: u64,
    ) -> Option<Self> {
        let declaration = header.resync()?;
        let past = match declaration.past {
            None => ResyncPast::Absent,
            Some(expected)
                if hashed_from_start
                    && offset == declaration.offset
                    && offset <= limit
                    && header.identifier().is_some() =>
            {
                past_outcome(expected, hash.finalize().as_bytes())
            }
            Some(_) => ResyncPast::NotChecked,
        };
        Some(Self {
            declared_offset: declaration.offset,
            reach,
            past,
        })
    }
}

#[derive(Debug)]
struct KeptItem {
    prefix: KeptPrefix,
    healed: bool,
    past: RecordHasher,
}

/// Retained bytes that recovery reads again, from `at`.
#[derive(Debug)]
struct Replay {
    bytes: Vec<u8>,
    at: usize,
}

#[derive(Debug)]
struct PendingFrame {
    capture: Box<FrameCapture>,
    position: u64,
    payload: PendingPayload,
    span_start: Option<u64>,
    before: Option<KeptItem>,
    framing_decided: bool,
}

impl PendingFrame {
    fn record_span(
        &mut self,
        previous: &KeptItem,
        spans: &mut SpanHistory<'_>,
    ) -> Result<(), ReadFailure> {
        if self.span_start.is_none() {
            let envelope = self.capture.envelope().expect("pending wire fields");
            self.span_start = Some(spans.position());
            spans.begin_item(previous.prefix.start());
            spans.advance(original_frame(&envelope, &previous.prefix)?)?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug)]
struct ItemLocation<'a> {
    position: u64,
    prefix: &'a KeptPrefix,
    span_start: Option<u64>,
}

fn original_frame<'a>(
    envelope: &FrameEnvelope<'a>,
    prefix: &'a KeptPrefix,
) -> Result<&'a [u8], ReadFailure> {
    if envelope.has_elision() {
        prefix.whole().ok_or(ReadFailure::MissingContent)
    } else {
        Ok(envelope.bytes())
    }
}

enum FramePayload {
    Stored(Option<StoredState>),
    Checked(PendingPayload),
}

#[derive(Debug)]
struct Context<'keys> {
    sealing: &'keys SealingInputs,
    failures: OpeningCounts,
    payload: PayloadBudget,
    decode_errors: DecodeErrors,
    formed: FormedBudget,
    values: Values<'keys>,
    visibility: VisibilityProgress,
    signatures: Arc<SignatureInputs<'keys>>,
}

#[derive(Debug)]
struct LostRun {
    offset: u64,
    // First input point at which the failed item is malformed. Every shorter
    // nonempty prefix of this item is torn.
    malformed_end: u64,
    end: u64,
    scanner: Option<Scanner>,
}

#[derive(Debug)]
struct CompleteLoss {
    run: CompleteRun,
    frame: FailedFrame,
    held: KeptPrefix,
    previous_heals: bool,
    witness_span: Option<u64>,
}

#[derive(Debug)]
enum FailedFrame {
    New(Box<FailedItem>),
    BrokenLink,
}

#[derive(Debug)]
struct FailedItem {
    item: InputItem,
    past: RecordHasher,
    payload: Option<PendingPayload>,
    provisional: ProvisionalItem,
}

#[derive(Debug)]
struct ProvisionalItem {
    left_out: u64,
    file_end: FileEnd,
}

/// Input tail that the reader could not finish walking.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Tail {
    /// EOF arrived inside a delimited item prefix.
    Torn {
        /// File-relative or record-relative byte offset, according to the finding.
        offset: u64,
        /// Number of encoded bytes covered by this record.
        length: u64,
    },
    /// The item-count capacity refused more input.
    ItemCount {
        /// File-relative or record-relative byte offset, according to the finding.
        offset: u64,
        /// Number of encoded bytes covered by this record.
        length: u64,
        /// Requested count when a capacity was exceeded.
        count: u64,
    },
    /// The input source reported a read failure.
    ReadFailed {
        /// File-relative or record-relative byte offset, according to the finding.
        offset: u64,
        /// Number of encoded bytes covered by this record.
        length: u64,
    },
    /// The tail has no valid item boundary.
    Undelimitable {
        /// File-relative or record-relative byte offset, according to the finding.
        offset: u64,
        /// Number of encoded bytes covered by this record.
        length: u64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Point {
    pub(super) end: bool,
    pub(super) file_end: FileEnd,
    pub(super) left_out: u64,
    pub(super) visibility: Visibility,
    pub(super) position: u64,
    pub(super) segment_end: Option<u64>,
    pub(super) segment_count: u64,
    pub(super) damage_before_failure: Option<Tail>,
    pub(super) committed_frames: u64,
    uncommitted_tail: Option<(u64, UncommittedFrameTail)>,
    pub(super) tail: Option<Tail>,
    pub(super) unprotected_tail: Option<UnprotectedTail>,
    pub(super) authentication: Option<SegmentAuthentication>,
}

impl Tail {
    const fn left_out(self) -> u64 {
        match self {
            Self::Torn { .. } => 1,
            // The undelimitable remainder only becomes a damaged region
            // when reading resumes. The recovery path counts it then.
            Self::Undelimitable { .. } | Self::ItemCount { .. } | Self::ReadFailed { .. } => 0,
        }
    }
}

fn file_end_at(tail: Option<Tail>, settled: FileEnd) -> FileEnd {
    match tail {
        Some(Tail::ItemCount { .. } | Tail::ReadFailed { .. }) => FileEnd::NotRead,
        Some(Tail::Undelimitable { .. }) => FileEnd::Undelimitable,
        Some(Tail::Torn { .. }) => FileEnd::Torn,
        None => settled,
    }
}

// While the witness is incomplete, its start is the last established boundary.
// A terminal observation can replay it only if all received bytes still fit.
fn projection_suffix<'a>(
    run: &CompleteRun,
    following: &'a KeptPrefix,
    terminal: bool,
) -> Option<(&'a [u8], u64)> {
    match following.whole() {
        Some(bytes) => Some((bytes, following.end())),
        None if !terminal && run.needs_witness() => Some((&[], following.start())),
        None => None,
    }
}

fn scan_result_run(
    run: &CompleteRun,
    (start, parts, past): (u64, [&[u8]; 3], RecordHasher),
    received: u64,
    terminal: bool,
    budget: &mut PayloadBudget,
) -> Result<(u64, Option<Recovered>), ScanError> {
    let boundary = if terminal || run.region_start().is_some() {
        received
    } else {
        run.last_complete_boundary()
    };
    if boundary < received {
        // Outside the last item boundary only an accepted recovery changes
        // the result. Its charges must not leak into the boundary result.
        let mut probe = budget.clone();
        match run.scan(start, parts, past.clone(), &mut probe, Some(received)) {
            result @ Ok((_, Some(_))) => {
                *budget = probe;
                return result;
            }
            Ok((_, None)) | Err(ScanError::Capacity { .. }) => {}
            Err(error) => return Err(error),
        }
    }
    run.scan(start, parts, past, budget, Some(boundary))
}

fn segment_end_at(tail: Option<Tail>, boundary: u64) -> u64 {
    match tail {
        Some(
            Tail::ItemCount { offset, .. }
            | Tail::Torn { offset, .. }
            | Tail::Undelimitable { offset, .. },
        ) => offset,
        Some(Tail::ReadFailed { .. }) | None => boundary,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct EndRecovery {
    finding: RecoveryFinding,
    projection: Option<Observation>,
}

struct EndBudgets<'a, 'prefix> {
    sealing: &'a SealingInputs,
    failures: OpeningCounts,
    payload: &'a mut PayloadBudget,
    decode_errors: DecodeErrors,
    formed: FormedBudget,
    values: Values<'prefix>,
    visibility: VisibilityProgress,
    skipped_registry: Option<NonZeroU64>,
    output: EndOutput<'a>,
}

pub(super) enum EndEvent {
    Profile(ProfileViolation),
    Opener(SegmentOpener),
    SegmentProgress(SegmentProgress),
    Frame(FrameFoldResult),
    Storage(StorageFinding),
    UncommittedTail(u64, UncommittedFrameTail),
    ItemFinding(ItemFinding),
    SegmentRecoveryRefusal(SegmentRecoveryRefusal),
    Sealing(super::SealNotice),
}

pub(super) struct EndOutput<'a> {
    deliver: &'a mut dyn FnMut(EndEvent),
    project_storage: bool,
    end: bool,
}

impl<'a> EndOutput<'a> {
    pub(super) fn new(deliver: &'a mut dyn FnMut(EndEvent)) -> Self {
        Self::at_point(true, deliver)
    }

    fn at_point(end: bool, deliver: &'a mut dyn FnMut(EndEvent)) -> Self {
        Self {
            deliver,
            project_storage: true,
            end,
        }
    }

    fn nested(&mut self, project_storage: bool) -> EndOutput<'_> {
        EndOutput {
            deliver: self.deliver,
            project_storage: self.project_storage && project_storage,
            end: self.end,
        }
    }

    fn storage(&mut self, finding: StorageFinding) {
        if self.project_storage {
            (self.deliver)(EndEvent::Storage(finding));
        }
    }

    fn uncommitted_tail(&mut self, segment: u64, chain: &Chain) {
        if let Some(tail) = chain.tail() {
            (self.deliver)(EndEvent::UncommittedTail(segment, tail));
        }
    }
}

fn segment_progress(
    ordinal: u64,
    chain: &Chain,
    authentication: &AuthenticationProgress,
    spans: &SpanHistory<'_>,
    recovery_damage: Option<Tail>,
) -> SegmentProgress {
    let suffix = match recovery_damage {
        Some(Tail::Undelimitable { offset, length }) => Some((offset, length)),
        _ => None,
    };
    SegmentProgress {
        frame_records: chain.frame_records(),
        anchored_frames: chain.anchored(),
        committed_frames: chain.committed(),
        authentication: authentication.summary(ordinal),
        unprotected_tail: spans.unprotected_tail_with_suffix(suffix),
    }
}

struct EndChain<'a> {
    seals: Seals<'a>,
    chain: Chain,
    lineage_ordinal: Option<u64>,
    registry: NonZeroU64,
    ordinal: u64,
    next_position: u64,
    opener: Digest,
    authentication: AuthenticationProgress,
    parity: ParityHistory,
    preceding_parity: Option<&'a ParityHistory>,
    content_stopped: bool,
    content: Content<'a>,
    spans: SpanHistory<'a>,
    file_end: FileEnd,
    storage: Storage<'a>,
    cadence: Option<Cadence>,
    profile_parity: Option<ParityCadence>,
}

#[derive(Clone, Copy)]
struct EndExtent<'a> {
    offset: u64,
    length: u64,
    bytes: Option<&'a [u8]>,
    staged: Option<u64>,
}

impl<'a> EndExtent<'a> {
    fn kept(prefix: &'a KeptPrefix, staged: Option<u64>) -> Self {
        Self {
            offset: prefix.start(),
            length: prefix.end() - prefix.start(),
            bytes: prefix.whole(),
            staged,
        }
    }

    fn record(self, spans: &mut SpanHistory<'_>, passes: bool) -> Result<(), ReadFailure> {
        if let Some(start) = self.staged {
            spans.settle_item(start, start + self.length, passes);
        } else {
            spans.begin_item(self.offset);
            spans.advance(self.bytes.ok_or(ReadFailure::MissingContent)?)?;
            spans.finish_item(passes);
        }
        Ok(())
    }

    fn logical_span(self, spans: &SpanHistory<'_>) -> core::ops::Range<u64> {
        let start = self.staged.unwrap_or_else(|| spans.position());
        start..start + self.length
    }
}

impl EndChain<'_> {
    fn project_progress(&self, output: &mut EndOutput<'_>, damage: Option<Tail>) {
        (output.deliver)(EndEvent::SegmentProgress(segment_progress(
            self.ordinal,
            &self.chain,
            &self.authentication,
            &self.spans,
            damage,
        )));
        if let Some(finding) = self
            .cadence
            .and_then(|cadence| cadence.finding(self.ordinal))
        {
            (output.deliver)(EndEvent::Profile(finding));
        }
    }

    fn opaque(
        &mut self,
        extent: EndExtent<'_>,
        closing: bool,
        classification: Result<u64, MalformedReason>,
        output: &mut EndOutput<'_>,
    ) -> Result<(), ReadFailure> {
        self.storage
            .frame(extent.offset, extent.length, None, |finding| {
                output.storage(finding);
            })?;
        if let Some(profile) = &mut self.profile_parity
            && let Some(missing) =
                profile.advance(self.next_position, extent.logical_span(&self.spans))
        {
            self.storage.hold_missing_spans(missing);
        }
        extent.record(&mut self.spans, false)?;
        self.content.mark_doubt();
        (output.deliver)(EndEvent::ItemFinding(ItemFinding {
            segment: self.ordinal,
            position: self.next_position,
            offset: extent.offset,
            length: extent.length,
            classification,
        }));
        self.next_position += 1;
        if !closing {
            self.file_end.observe_uncommitted();
        }
        Ok(())
    }

    fn settle_pending(
        &mut self,
        pending: Option<&PendingFrame>,
        previous: Option<&KeptItem>,
        witness: Option<&FrameEnvelope<'_>>,
        budget: &mut EndBudgets<'_, '_>,
        signatures: &SignatureInputs<'_>,
    ) -> Result<u64, ReadFailure> {
        if let Some(pending) = pending
            && let Some(link) = self.chain.decide(witness)
            && let Some(frame) = pending.capture.envelope()
        {
            let previous = previous.expect("a pending frame owns the last item");
            return self.retain(
                frame,
                link,
                Some(&pending.payload),
                budget,
                signatures,
                EndExtent::kept(&previous.prefix, pending.span_start),
            );
        }
        Ok(0)
    }

    fn retain(
        &mut self,
        envelope: FrameEnvelope<'_>,
        link: LinkCheck,
        prepared: Option<&PendingPayload>,
        budget: &mut EndBudgets<'_, '_>,
        signatures: &SignatureInputs<'_>,
        extent: EndExtent<'_>,
    ) -> Result<u64, ReadFailure> {
        let prior_omitted = self.seals.before(
            self.registry,
            Some(&envelope),
            self.next_position,
            &mut |record, _| (budget.output.deliver)(EndEvent::Frame(record)),
        )?;
        let wire = envelope.check_wire_with_link(link, self.registry);
        budget
            .visibility
            .observe(wire.frame_type, Some(self.registry));
        let kind = wire.kind;
        let newly_omitted = self
            .seals
            .layout(self.registry, self.ordinal, kind, &mut |n| {
                (budget.output.deliver)(EndEvent::Sealing(n));
            });
        let forbidden = self.seals.forbids(kind);
        self.storage
            .frame(extent.offset, extent.length, kind, &mut |f| {
                budget.output.storage(f);
            })?;
        let checked_payload;
        let (payload_malformed, payload, stored, decoded, mut verdict) =
            if let Some(prepared) = prepared {
                (
                    prepared.malformed(),
                    prepared.parity_payload(),
                    prepared.stored(),
                    prepared.verified_bytes(&envelope)?,
                    prepared.verdict(),
                )
            } else {
                checked_payload = budget
                    .decode_errors
                    .checked(envelope.check_payload(wire.payload, budget.payload))?;
                (
                    checked_payload.malformed,
                    ParityPayload::from(&checked_payload.state),
                    checked_payload.stored,
                    match &checked_payload.state {
                        PayloadState::Verified(bytes) => Some(bytes.as_ref()),
                        _ => None,
                    },
                    PayloadVerdict::read(&checked_payload.state),
                )
            };
        let payload_malformed = wire
            .decoded_snapshot_error(&envelope, decoded)
            .or(payload_malformed);
        let (malformed, claim) = envelope.commit_claim(&wire, payload_malformed, budget.payload);
        let mut skipped_rebuilds = Vec::new();
        let mut findings = FrameFindings {
            wire: malformed.filter(|_| kind != Some(FrameType::Parity)),
            ..FrameFindings::default()
        };
        if let (Some(FrameType::Index), Some(decoded)) = (kind, decoded)
            && !forbidden
            && malformed.is_none()
            && link.state != LinkState::Broken
        {
            match index::check(
                &envelope,
                decoded,
                self.registry,
                self.chain.head(),
                self.chain.range(),
            ) {
                Ok(index) => findings.index_mismatches = index.mismatches(),
                Err(error) => {
                    findings.content =
                        Some(ContentFinding::read(ReadFailure::Content(error), false)?);
                }
            }
        }
        if !envelope.transparent() {
            let span = extent.logical_span(&self.spans);
            extent.record(
                &mut self.spans,
                ordinary_item_passes(
                    link.state,
                    malformed.is_some() || findings.content.is_some(),
                    stored,
                    matches!(payload, ParityPayload::Verified),
                ),
            )?;
            if let Some(profile) = &mut self.profile_parity {
                if let Some(missing) = profile.advance(self.next_position, span) {
                    self.storage.hold_missing_spans(missing);
                }
                self.storage.due_spans(|position, count| {
                    (budget.output.deliver)(EndEvent::Profile(ProfileViolation::stream(
                        self.ordinal,
                        StreamCheck::ParityMissing,
                        position,
                        count,
                    )));
                });
            }
        }
        let stopped = self.content_stopped;
        self.content_stopped |= matches!(wire.unknown_type, Some(UnknownFrameType::Critical(_)));
        let mut parity_unknown = false;
        if kind == Some(FrameType::Parity) {
            let observation = self.parity.inspect_state(
                &envelope,
                (
                    link.state,
                    wire.parity_envelope_damaged || malformed.is_some(),
                    payload,
                ),
                self.chain.head(),
                self.registry,
                stopped,
                self.preceding_parity,
            )?;
            let check = self.parity.record(observation);
            parity_unknown = matches!(check, ParityCheck::UnknownGeometry { .. });
            if let Some(profile) = &mut self.profile_parity
                && let Some(span) = check.stream_profile_span(&envelope)
            {
                profile.parity(self.next_position, span);
            }
            findings.parity = Segment::report_parity(&mut self.spans, check);
        }
        let ordinary = self.chain.range().count().get() - 1;
        let class = link.frame_class(envelope.transparent(), wire.frame_type);
        let commit = self
            .chain
            .retain(link, claim, self.next_position, class)
            .map_err(crate::v2::SegmentCheckError::Range)
            .map_err(ReadFailure::Segment)?;
        if link.effective_identifier.is_some()
            && let Some(cadence) = &mut self.cadence
            && let Some(finding) = cadence.frame(
                self.ordinal,
                self.next_position,
                commit.is_some_and(|commit| commit.valid),
            )
        {
            (budget.output.deliver)(EndEvent::Profile(finding));
        }
        if self.registry.get() >= crate::v2::snapshot::transport::REGISTRY.get() {
            self.storage.snapshot.frame(
                extent.offset,
                self.next_position,
                &self.opener,
                &envelope,
                crate::v2::snapshot::linked_payload(
                    link,
                    decoded,
                    matches!(verdict, PayloadVerdict::Unchecked(_)),
                    stored,
                    malformed,
                ),
                commit.map(|c| c.valid),
            );
        }
        let (signature_checks, authenticates) = if let Some(id) = link.effective_identifier {
            let scope = SignatureScope {
                registry: self.registry,
                header: &self.opener,
                identifier: &id,
                ordinary,
                run_start: self.authentication.run_start,
                link_holds: link.state != LinkState::Broken,
                eligible: kind != Some(FrameType::Commit)
                    || commit.is_some_and(|commit| commit.valid),
            };
            let fields = (wire.signatures_valid
                && budget
                    .payload
                    .admits_content(envelope.field_length(FrameField::Signatures)))
            .then(|| envelope.read_field(FrameField::Signatures));
            self.authentication
                .record_frame(signatures, fields, scope, kind)?
        } else {
            (Vec::new(), false)
        };
        record_frame_end(
            &mut self.file_end,
            envelope.transparent(),
            kind,
            commit,
            authenticates,
        );
        let mut fold = if forbidden {
            findings.mark_sealing_wire(crate::v2::sealing::FORBIDDEN_INDEX);
            FrameFold::Opaque(OpaqueReason::Malformed)
        } else {
            FrameFold::checked(
                &wire,
                malformed.is_some()
                    || matches!(findings.content, Some(ContentFinding::Malformed(_))),
                payload,
                stopped,
                &envelope,
                parity_unknown || matches!(findings.content, Some(ContentFinding::Unknown { .. })),
            )
        };
        let mut pending_key = None;
        let mut suppression = kind == Some(FrameType::Suppress);
        self.seals.note_envelope(
            &envelope,
            self.registry,
            link.effective_identifier.map(|_| ordinary),
        )?;
        if fold == FrameFold::Folded
            && let (Some(kind), Some(bytes)) = (kind, decoded)
        {
            let mut check = |input: Input<'_>| {
                let checks = self
                    .content
                    .check(input, &mut budget.values, &mut budget.formed)?;
                let units = checks.unit_count;
                Ok((checks, units))
            };
            let result = match kind {
                FrameType::Keys => self
                    .seals
                    .prepare(
                        self.next_position,
                        self.registry,
                        &envelope,
                        bytes,
                        budget.sealing,
                    )
                    .map(|key| {
                        pending_key = Some(key);
                        None
                    }),
                FrameType::Sealed => self
                    .seals
                    .open(
                        &envelope,
                        bytes,
                        &mut sealing::Scope {
                            inputs: budget.sealing,
                            failures: &mut budget.failures,
                            budget: budget.payload,
                            registry: self.registry,
                            opener: &self.opener,
                            ordinal: ordinary,
                        },
                        check,
                    )
                    .map(|(inner, checks)| {
                        suppression = inner == InnerKind::Suppress;
                        budget.visibility.folded_seal(suppression);
                        checks
                    }),
                _ => check(Input {
                    kind,
                    content: envelope.read_field(FrameField::Content),
                    bytes,
                })
                .map(|(checks, _)| Some(checks)),
            };
            match result {
                Ok(Some(mut checks)) => {
                    skipped_rebuilds = findings.retain_content(&mut checks);
                }
                Ok(None) => {}
                Err(error) if matches!(kind, FrameType::Sealed | FrameType::Keys) => {
                    fold = sealing::refusal(error, &mut findings, &mut verdict)?;
                    self.content_stopped |=
                        fold == FrameFold::Opaque(OpaqueReason::UnsupportedCritical);
                }
                Err(error) => {
                    let finding = ContentFinding::read(error, kind.critical())?;
                    self.content_stopped |= finding.reason() == OpaqueReason::UnsupportedCritical;
                    findings.content = Some(finding);
                    fold = FrameFold::Opaque(finding.reason());
                }
            }
        } else {
            self.content.omit(
                &envelope,
                (kind, link.state, malformed.is_none() && decoded.is_some()),
                budget.payload,
                &mut budget.values,
                stopped,
            )?;
        }
        if suppression && fold == FrameFold::Folded {
            self.authentication.count_folded_suppression(authenticates);
        }
        let result = FrameFoldResult {
            class,
            authenticated: self.authentication.authenticated_frames(),
            segment: self.ordinal,
            position: self.next_position,
            offset: extent.offset,
            length: extent.length,
            frame_type: wire.frame_type,
            state: fold,
            checks: FrameChecks {
                link: link.state,
                stored,
                payload: verdict,
                commit,
                unknown_type: wire.unknown_type,
            },
            findings,
            signatures: signature_checks,
            skipped_rebuilds,
        };
        if let Some(key) = pending_key {
            self.seals.wait(key, result, link.effective_identifier);
        } else {
            (budget.output.deliver)(EndEvent::Frame(result));
        }
        self.next_position += 1;
        self.seals.emit_findings(self.ordinal, &mut |n| {
            (budget.output.deliver)(EndEvent::Sealing(n));
        });
        self.seals.index_fold(kind, fold);
        Ok(prior_omitted + newly_omitted + fold.left_out())
    }
}

fn opaque_classification(
    classification: Result<ItemKind, MalformedReason>,
) -> Result<Result<u64, MalformedReason>, ReadFailure> {
    match classification {
        Ok(ItemKind::Unknown(code)) => Ok(Ok(code)),
        Err(reason) => Ok(Err(reason)),
        Ok(kind) => Err(ReadFailure::Item(kind)),
    }
}

fn recovery_damage(bytes: &[u8], offset: u64, length: u64) -> Result<Option<Tail>, ReadFailure> {
    let prefix = bytes
        .get(..usize::try_from(length).map_err(|_| ReadFailure::MissingContent)?)
        .ok_or(ReadFailure::MissingContent)?;
    match Item::first(prefix) {
        Err(error) if matches!(error.kind(), DecodeErrorKind::Truncated) => {
            Ok(Some(Tail::Torn { offset, length }))
        }
        Err(error) if matches!(error.kind(), DecodeErrorKind::Malformed(_)) => {
            Ok(Some(Tail::Undelimitable { offset, length }))
        }
        Err(error) => Err(ReadFailure::Framing(error)),
        Ok(_) => Ok(None),
    }
}

fn observed_item(bytes: &[u8]) -> Result<(Option<Item<'_>>, bool), ReadFailure> {
    match Item::first(bytes) {
        Ok(item) => Ok((item, false)),
        Err(cause) => match cause.kind() {
            DecodeErrorKind::Truncated => Ok((None, false)),
            DecodeErrorKind::Malformed(_) => Ok((None, true)),
            _ => Err(ReadFailure::Framing(cause)),
        },
    }
}

#[derive(Debug)]
struct Segment {
    seals: Seals<'static>,
    ordinal: u64,
    lineage_ordinal: Option<u64>,
    registry: NonZeroU64,
    next_position: u64,
    chain: Chain,
    content: Content<'static>,
    parity: ParityHistory,
    spans: SpanHistory<'static>,
    opener: Digest,
    authentication: AuthenticationProgress,
    storage: Storage<'static>,
    content_stopped: bool,
    file_end: FileEnd,
    seal: Seal,
    cadence: Option<Cadence>,
    profile_parity: Option<ParityCadence>,
}

/// Whether every segment before the live one ended sealed and undamaged, for
/// [`Stream::sealed_end`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Earlier {
    Sealed,
    Unsealed,
}

/// Where the live segment's committed bytes end, for [`Stream::sealed_end`].
///
/// A valid commit ends the committed bytes at its own end, and a transparent
/// frame or a closing-hint item after it (a cosignature, a parity frame)
/// moves that end without opening new content. An index frame after the
/// commit starts a closable writer's closing material, which stays open
/// through its parity frame and offsets item until its locator closes the
/// segment at the locator's end. Anything else reopens the segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Seal {
    Open,
    Committed(u64),
    Closing,
    Closed(u64),
}

impl Seal {
    const fn after_frame(
        self,
        valid_commit: bool,
        transparent: bool,
        index: bool,
        end: u64,
    ) -> Self {
        match self {
            _ if valid_commit => Self::Committed(end),
            Self::Committed(_) | Self::Closing if index => Self::Closing,
            Self::Committed(_) if transparent => Self::Committed(end),
            Self::Closing if transparent => Self::Closing,
            _ => Self::Open,
        }
    }

    const fn after_closing_hint(self, end: u64) -> Self {
        match self {
            Self::Committed(_) => Self::Committed(end),
            Self::Closed(_) => Self::Closed(end),
            Self::Closing | Self::Open => self,
        }
    }

    const fn after_storage_item(self, locator: bool, end: u64) -> Self {
        match self {
            Self::Committed(_) | Self::Closing if locator => Self::Closed(end),
            Self::Committed(_) | Self::Closing => Self::Closing,
            Self::Open | Self::Closed(_) => Self::Open,
        }
    }

    const fn end(self) -> Option<u64> {
        match self {
            Self::Committed(end) | Self::Closed(end) => Some(end),
            Self::Open | Self::Closing => None,
        }
    }
}

fn record_frame_end(
    end: &mut FileEnd,
    transparent: bool,
    kind: Option<FrameType>,
    commit: Option<CommitCheck>,
    authenticates: bool,
) {
    if commit.is_some_and(|check| check.valid) {
        end.observe_commit(authenticates);
    } else if !transparent && kind != Some(FrameType::Index) {
        end.observe_uncommitted();
    }
}

impl<'keys> Stream<'keys> {
    /// Start a stream with the given read capacity and default signature inputs.
    #[must_use]
    pub fn new(limits: ReadCapacity) -> Self {
        Self::with_signatures(limits, SignatureInputs::default())
    }

    pub(super) fn for_blob_archive(limits: ReadCapacity) -> Self {
        Self::with_shared_signatures(limits, Arc::default(), &NO_KEYS, DecodeErrors::Propagate)
    }

    /// Start a stream using the given capacity and caller-supplied signature inputs.
    #[must_use]
    pub fn with_signatures(limits: ReadCapacity, signatures: SignatureInputs<'keys>) -> Self {
        Self::with_inputs(limits, signatures, None)
    }

    /// Start a stream with the caller's signature inputs and checked private keys.
    #[must_use]
    pub fn with_inputs(
        limits: ReadCapacity,
        signatures: SignatureInputs<'keys>,
        sealing: Option<&'keys SealingInputs>,
    ) -> Self {
        Self::with_shared_signatures(
            limits,
            Arc::new(signatures),
            sealing.unwrap_or(&NO_KEYS),
            DecodeErrors::Summarize,
        )
    }

    /// Start a stream whose first byte is at file offset `origin`.
    ///
    /// Every offset the stream reports (positions, segment ends, tails,
    /// recovered openers) and the place a resync opener declares are in file
    /// coordinates, and the first item is treated as the start of the input:
    /// it must be a segment opener, and a byte that is not one is reported as
    /// a framing finding, as at offset zero.
    ///
    /// The caller holds the invariant that `origin` is a segment start it has
    /// established. An end reported by [`Stream::sealed_end`] over the same
    /// file qualifies only when an opener stands there: the end can also
    /// mark a committed prefix of a segment its writer has not finished, or
    /// one an indexed writer later closes in place, and a restart there meets
    /// that segment's remaining frames, not an opener. Findings that relate a segment to the segments
    /// before it, such as the lineage finding of an opener, see only the
    /// segments this stream reads, and resync past digests are not checked,
    /// because the stream has not hashed the bytes before `origin`.
    ///
    /// Segment ordinals count the segments this stream reads: the segment at
    /// `origin` is ordinal zero. A caller that combines reads of one file
    /// correlates segments by their absolute opener offset, not by ordinal.
    #[must_use]
    pub fn starting_at(limits: ReadCapacity, origin: u64) -> Self {
        Self::new(limits).at_origin(origin)
    }

    /// Return to the state of [`Stream::starting_at`] for the segment that
    /// begins at `origin`, with the same capacity and signature inputs.
    ///
    /// Everything read so far, including a recorded failure, is discarded, so
    /// a stream that stopped can read the next segment. A caller that holds a
    /// [`ResultCursor`] from before the restart creates a new cursor: the
    /// cursor's baseline and its ordinals belong to the discarded session.
    pub fn restart_at(&mut self, origin: u64) {
        let fresh = Self::with_shared_signatures(
            self.limits,
            Arc::clone(&self.context.signatures),
            self.context.sealing,
            self.context.decode_errors,
        )
        .at_origin(origin);
        *self = fresh;
    }

    fn at_origin(mut self, origin: u64) -> Self {
        self.origin = origin;
        self.input =
            InputItem::starting_at(origin, self.limits.payload.stored_bytes_per_frame, origin);
        self.last_scanned_end = origin;
        self
    }

    fn with_shared_signatures(
        limits: ReadCapacity,
        signatures: Arc<SignatureInputs<'keys>>,
        sealing: &'keys SealingInputs,
        decode_errors: DecodeErrors,
    ) -> Self {
        Self {
            input: InputItem::new(0, limits.payload.stored_bytes_per_frame),
            origin: 0,
            replays: Vec::new(),
            fresh: Vec::new(),
            limits,
            observed: 0,
            left_out: 0,
            segment: None,
            earlier: Earlier::Sealed,
            next_ordinal: 0,
            skipped_items: None,
            skipped_registry: None,
            pending: None,
            span_in_flight: None,
            context: Context {
                sealing,
                failures: OpeningCounts::default(),
                payload: PayloadBudget::new(limits.payload),
                decode_errors,
                formed: FormedBudget::new(limits.formed_bytes),
                values: Values::default(),
                visibility: VisibilityProgress::default(),
                signatures,
            },
            stop: None,
            feed_failed: false,
            lost: None,
            complete_loss: None,
            last_scanned_end: 0,
            previous: None,
            legacy: None,
            retain_legacy: true,
            dispatch_rejection: None,
            dispatch_stopped: false,
            initial_recovery_refusal: None,
            past: RecordHasher::new_derive_key(UNIT_CONTEXT),
            item_past: RecordHasher::new_derive_key(UNIT_CONTEXT),
        }
    }

    fn point(&self, end: bool) -> Point {
        let position = match self.stop {
            Some(Tail::ItemCount { offset, length, .. }) => offset + length,
            Some(Tail::ReadFailed { offset, .. }) => offset,
            _ => {
                if let Some(legacy) = &self.legacy {
                    legacy.len()
                } else {
                    self.complete_loss.as_ref().map_or_else(
                        || {
                            self.lost
                                .as_ref()
                                .map_or_else(|| self.input.prefix.end(), |run| run.end)
                        },
                        |loss| loss.held.end().max(self.input.prefix.end()),
                    )
                }
            }
        };
        let end = end && !matches!(self.stop, Some(Tail::ReadFailed { .. }));
        let damaged = self
            .lost
            .as_ref()
            .map(|run| Tail::Undelimitable {
                offset: run.offset,
                length: run.end - run.offset,
            })
            .or_else(|| {
                let loss = self.complete_loss.as_ref()?;
                let offset = loss.run.region_start()?;
                Some(Tail::Undelimitable {
                    offset,
                    length: position - offset,
                })
            });
        let tail = self.stop.or(damaged).or_else(|| {
            let offset = self.input.prefix.start();
            (end && self.legacy.is_none() && position > offset).then_some(Tail::Torn {
                offset,
                length: position - offset,
            })
        });
        let mut settled_end = self
            .segment
            .as_ref()
            .map_or(FileEnd::NoCommit, |segment| segment.file_end);
        let mut pending_left_out = 0;
        let mut visibility = self.context.visibility;
        if let Some(frame) = self
            .pending
            .as_ref()
            .and_then(|pending| pending.capture.envelope())
        {
            let code = frame.read_field(FrameField::FrameType).uint().ok();
            if let Some(segment) = &self.segment {
                visibility.observe(code, Some(segment.registry));
            }
            let kind = code.and_then(FrameType::from_code);
            pending_left_out = u64::from(kind != Some(FrameType::Parity));
            record_frame_end(&mut settled_end, frame.transparent(), kind, None, false);
        }
        if let Some(loss) = &self.complete_loss
            && let FailedFrame::New(failed) = &loss.frame
        {
            if loss.previous_heals {
                pending_left_out = 0;
            }
            pending_left_out += failed.provisional.left_out;
            settled_end = failed.provisional.file_end;
            if let (Some(frame), Some(segment)) = (
                failed.item.frame().and_then(FrameCapture::envelope),
                &self.segment,
            ) {
                visibility.observe(
                    frame.read_field(FrameField::FrameType).uint().ok(),
                    Some(segment.registry),
                );
            }
        }
        let boundary = if let Some(lost) = &self.lost {
            lost.offset
        } else if let Some(loss) = &self.complete_loss {
            loss.run.last_complete_boundary()
        } else {
            self.input.prefix.start()
        };
        Point {
            end,
            file_end: file_end_at(tail, settled_end),
            left_out: self.left_out + pending_left_out + tail.map_or(0, Tail::left_out),
            position,
            segment_end: (self.next_ordinal != 0).then(|| segment_end_at(tail, boundary)),
            segment_count: self.next_ordinal,
            damage_before_failure: if matches!(tail, Some(Tail::ReadFailed { .. })) {
                damaged
            } else {
                None
            },
            visibility: visibility
                .finish_with(self.segment.as_ref().map(|segment| &segment.authentication)),
            committed_frames: self
                .segment
                .as_ref()
                .map_or(0, |segment| segment.chain.committed()),
            uncommitted_tail: self
                .segment
                .as_ref()
                .and_then(|segment| segment.chain.tail().map(|tail| (segment.ordinal, tail))),
            tail,
            unprotected_tail: self
                .segment
                .as_ref()
                .and_then(|segment| segment.spans.unprotected_tail()),
            authentication: self
                .segment
                .as_ref()
                .map(|segment| segment.authentication.summary(segment.ordinal)),
        }
    }

    /// The end offset of the last segment when the input fed so far stands
    /// exactly there, or `None`.
    ///
    /// `Some(end)` means the whole input is complete segments and the last
    /// segment ends exactly at `end` in one of two ways: its last content
    /// frame is a valid commit, followed only by transparent frames or
    /// closing-hint items such as a cosignature, or a closable segment's
    /// closing material (its index frame, parity frame and offsets item after
    /// its last commit) ends with its locator. Nothing follows: no byte of a partly read item, no
    /// uncommitted frame, no recovery or unresolved tail, no recorded read
    /// failure and no failed feed. A commit's validity may come with
    /// authentication or without it. `end` is the absolute offset of the
    /// first byte after that commit or locator. Every earlier segment of the
    /// fed prefix must itself have ended sealed and undamaged: an earlier
    /// segment left uncommitted or unclosed, a damaged stretch before a
    /// recovered opener and an unreadable opener make the answer `None` for
    /// the rest of the stream. Closing material without its
    /// locator, and bytes of a following opener, even a complete one, make
    /// the answer `None` until the segment ends again.
    ///
    /// A seal marks a committed prefix, not a restart point: a writer can
    /// still append to the segment, and an indexed writer can close it in
    /// place after the commit. A restart offset also needs an opener there.
    ///
    /// The query allocates nothing, does not disturb a later [`Stream::feed`]
    /// and never fails. It is stricter than a
    /// [`PointChange::FileEnd`](super::PointChange::FileEnd) carrying
    /// [`FileEnd::AtValidCommit`] or [`FileEnd::AtAuthenticatedCommit`], which
    /// stays set while closing material follows the commit and does not state
    /// that no tail follows.
    #[must_use]
    pub fn sealed_end(&self) -> Option<u64> {
        if self.feed_failed
            || self.stop.is_some()
            || self.lost.is_some()
            || self.complete_loss.is_some()
            || self.legacy.is_some()
            || self.pending.is_some()
            || self.earlier == Earlier::Unsealed
        {
            return None;
        }
        let point = self.point(false);
        let sealed = self.segment.as_ref().and_then(|segment| segment.seal.end());
        (point.tail.is_none()
            && matches!(
                point.file_end,
                FileEnd::AtValidCommit | FileEnd::AtAuthenticatedCommit
            )
            && point.uncommitted_tail.is_none()
            && sealed == Some(point.position))
        .then_some(point.position)
    }

    /// Record a terminal input source failure with the requested byte count.
    pub fn read_failed(&mut self, length: u64) {
        if self.stop.is_none() && !self.dispatch_stopped {
            self.stop = Some(Tail::ReadFailed {
                offset: self.point(false).position,
                length,
            });
        }
    }

    #[cfg(test)]
    pub(super) fn end_point(&self) -> Result<Point, ReadFailure> {
        Ok(self.observe_end(&mut |_| {})?.point)
    }

    /// Return summary replacements and deliver changes to temporary frame records.
    pub fn result_delta(
        &self,
        end: bool,
        cursor: &mut ResultCursor,
        deliver: impl FnMut(FrameFoldChange<'_>),
    ) -> Result<PointChanges, ReadFailure> {
        if self.feed_failed {
            return Err(ReadFailure::ForwardStopped);
        }
        let mut folds = Vec::new();
        let mut admission = Ok(());
        let mut storage = Vec::new();
        let mut openers = Vec::new();
        let mut segments = Vec::new();
        let mut items = Vec::new();
        let mut recovery_refusal = None;
        let mut sealing = Vec::new();
        let mut profile = Vec::new();
        let mut tails = Vec::new();
        let mut record = |item| {
            if admission.is_ok() {
                admission = match item {
                    EndEvent::Opener(opener) => crate::v2::fields::push(&mut openers, opener),
                    EndEvent::SegmentProgress(progress) => {
                        crate::v2::fields::push(&mut segments, progress)
                    }

                    EndEvent::Frame(frame) => crate::v2::fields::push(&mut folds, frame),
                    EndEvent::Storage(finding) => crate::v2::fields::push(&mut storage, finding),
                    EndEvent::ItemFinding(item) => crate::v2::fields::push(&mut items, item),
                    EndEvent::SegmentRecoveryRefusal(refusal) => {
                        recovery_refusal = Some(refusal);
                        Ok(())
                    }

                    EndEvent::Sealing(notice) => crate::v2::fields::push(&mut sealing, notice),
                    EndEvent::Profile(finding) => crate::v2::fields::push(&mut profile, finding),
                    EndEvent::UncommittedTail(segment, tail) => {
                        crate::v2::fields::push(&mut tails, (segment, tail))
                    }
                };
            }
        };
        let mut output = EndOutput::at_point(end, &mut record);
        let observation = self.observe_point_with(&mut output)?;
        admission?;
        if let Some(tail) = observation.point.uncommitted_tail {
            crate::v2::fields::push(&mut tails, tail)?;
        }
        cursor.advance(
            &observation,
            crate::v2::forward::result::CursorProjection {
                folds,
                storage,
                openers,
                segments,
                items,
                recovery_refusal,
                sealing,
                profile,
                tails,
            },
            deliver,
        )
    }

    /// Supply the current EOF summary and the fold states of frames considered
    /// only for this observation. The callback receives no arrival items.
    #[cfg(test)]
    pub(super) fn observe_end(
        &self,
        deliver: &mut dyn FnMut(FrameFoldResult),
    ) -> Result<Observation, ReadFailure> {
        self.observe_end_with(&mut EndOutput::new(&mut |item| {
            if let EndEvent::Frame(frame) = item {
                deliver(frame);
            }
        }))
    }

    pub(super) fn observe_end_with(
        &self,
        output: &mut EndOutput<'_>,
    ) -> Result<Observation, ReadFailure> {
        self.observe_point_with(output)
    }

    fn observe_point_with(&self, output: &mut EndOutput<'_>) -> Result<Observation, ReadFailure> {
        output.end &= !matches!(self.stop, Some(Tail::ReadFailed { .. }));
        let mut budget = self.context.payload.clone();
        let recovery = self.project_recovery(&mut budget, output)?;
        let mut observation = match recovery.and_then(|recovery| recovery.projection) {
            Some(projection) => projection,
            None => self.retained_observation(output.end, &mut budget, output)?,
        };
        observation.recovery = recovery.map(|recovery| recovery.finding);
        Ok(observation)
    }

    fn storage_findings(&self) -> [Option<StorageFinding>; 2] {
        self.segment.as_ref().map_or([None; 2], |segment| {
            if self.pending.is_some() {
                segment.storage.findings_before_frame_settles()
            } else {
                segment.storage.findings()
            }
        })
    }

    /// Probe recovery at a declared input end using a separate charge ledger.
    /// The active cursor, pending link and arrival listing keep their state.
    #[cfg(test)]
    fn end_recovery(&self) -> Result<Option<EndRecovery>, ReadFailure> {
        self.project_recovery(
            &mut self.context.payload.clone(),
            &mut EndOutput::new(&mut |_| {}),
        )
    }

    fn project_recovery(
        &self,
        budget: &mut PayloadBudget,
        output: &mut EndOutput<'_>,
    ) -> Result<Option<EndRecovery>, ReadFailure> {
        if matches!(self.stop, Some(Tail::ItemCount { .. }))
            || self.legacy.is_some()
            || self.lost.is_some()
        {
            return Ok(None);
        }
        let remaining = self.limits.items - self.observed;
        let input = &self.input.prefix;
        if let Some(loss) = &self.complete_loss {
            let failed = self.complete_loss_prefix(loss);
            let following = if loss.run.needs_witness() {
                input
            } else {
                &loss.held
            };
            return self.probe_end_run(
                &loss.run,
                failed,
                following,
                loss.previous_heals,
                budget,
                output,
            );
        }
        // A failed read decides a complete frame that still needs a witness.
        // An incomplete item does not itself lose framing without declared end.
        let read_failed = matches!(self.stop, Some(Tail::ReadFailed { .. }));
        if (output.end || read_failed)
            && let Some(pending) = &self.pending
            && !pending.framing_decided
        {
            let last = self.previous.as_ref().expect("the pending frame was last");
            let run = CompleteRun::new(last.prefix.end(), remaining);
            let result = self.probe_end_run(
                &run,
                (&last.prefix, &last.past, pending.before.as_ref()),
                input,
                false,
                budget,
                output,
            )?;
            if result.is_some() {
                return Ok(result);
            }
        }
        if !output.end || read_failed || input.start() == input.end() {
            return Ok(None);
        }
        let run = CompleteRun::new(input.end(), remaining);
        let following = KeptPrefix::new(input.end(), 0);
        let preceding = self.previous.as_ref().filter(|_| self.pending.is_none());
        self.probe_end_run(
            &run,
            (input, &self.item_past, preceding),
            &following,
            false,
            budget,
            output,
        )
    }

    fn retained_observation(
        &self,
        end: bool,
        budget: &mut PayloadBudget,
        output: &mut EndOutput<'_>,
    ) -> Result<Observation, ReadFailure> {
        let mut observation = Observation {
            point: self.point(end),
            recovery: None,
            storage: self.storage_findings(),
        };
        let point = &mut observation.point;
        if self.next_ordinal == 0 && self.dispatch_rejection.is_some() {
            return Ok(observation);
        }
        let pending = self.pending.is_some() || self.complete_loss.is_some();
        if !pending {
            if let Some(segment) = &self.segment {
                (output.deliver)(EndEvent::SegmentProgress(segment.progress(None)));
            }
            if let Some(record) = self
                .segment
                .as_ref()
                .map(|s| s.seals.project_pending())
                .transpose()?
                .flatten()
            {
                point.left_out += 1;
                (output.deliver)(EndEvent::Frame(record));
            }
            if let Some(finding) = self.segment.as_ref().and_then(|segment| {
                segment
                    .cadence
                    .and_then(|cadence| cadence.finding(segment.ordinal))
            }) {
                (output.deliver)(EndEvent::Profile(finding));
            }
            return Ok(observation);
        }
        // A source failure retains the complete items already received.
        // Its non-final point does not scan a partial item or deliver arrivals.
        let mut budget = EndBudgets {
            sealing: self.context.sealing,
            failures: self.context.failures.try_clone()?,
            payload: budget,
            decode_errors: self.context.decode_errors,
            formed: self.context.formed.clone(),
            values: self.context.values.suffix(),
            visibility: self.context.visibility,
            skipped_registry: self.skipped_registry,
            // A live pending frame already projects provisional placement.
            output: output.nested(self.complete_loss.is_some()),
        };
        let mut scope = self
            .segment
            .as_deref()
            .map(Segment::end_chain)
            .transpose()?;
        let Some(loss) = &self.complete_loss else {
            if let Some(scope) = &mut scope {
                point.left_out = self.left_out + point.tail.map_or(0, Tail::left_out);
                point.left_out += scope.settle_pending(
                    self.pending.as_ref(),
                    self.previous.as_ref(),
                    None,
                    &mut budget,
                    &self.context.signatures,
                )?;
                if let Some(record) = scope.seals.project_pending()? {
                    point.left_out += 1;
                    (budget.output.deliver)(EndEvent::Frame(record));
                }
                point.committed_frames = scope.chain.committed();
                point.uncommitted_tail = scope.chain.tail().map(|tail| (scope.ordinal, tail));
                point.authentication = Some(scope.authentication.summary(scope.ordinal));
                point.visibility = budget.visibility.finish_with(Some(&scope.authentication));
                point.unprotected_tail = scope.spans.unprotected_tail();
                point.file_end = file_end_at(point.tail, scope.file_end);
                scope.project_progress(&mut budget.output, None);
            }
            return Ok(observation);
        };
        let mut next_ordinal = self.next_ordinal;
        point.left_out = self.left_out;
        let held = (!loss.run.needs_witness())
            .then(|| loss.held.whole())
            .flatten();
        let first = held.unwrap_or_default();
        let (first_item, first_damaged) = observed_item(first)?;
        let witness = first_item
            .map(Item::frame)
            .transpose()
            .map_err(ReadFailure::Framing)?
            .flatten();
        match &loss.frame {
            FailedFrame::New(failed) => {
                let FailedItem { item, payload, .. } = failed.as_ref();
                let envelope = item.frame().and_then(FrameCapture::envelope);
                if let Some(scope) = &mut scope {
                    point.left_out += scope.settle_pending(
                        self.pending.as_ref(),
                        self.previous.as_ref(),
                        envelope.as_ref(),
                        &mut budget,
                        &self.context.signatures,
                    )?;
                }
                if let Some(prefix) = item.prefix.whole() {
                    let extent = EndExtent::kept(&item.prefix, self.span_in_flight);
                    let (item, _) = observed_item(prefix)?;
                    if let Some(item) = item {
                        point.left_out += self.retain_end_item(
                            (&mut scope, &mut next_ordinal),
                            (item, envelope),
                            witness.as_ref(),
                            payload.as_ref(),
                            &mut budget,
                            (extent, &failed.past),
                        )?;
                    }
                } else if let (Some(scope), Some(envelope)) = (&mut scope, envelope) {
                    let link = envelope.check_link(scope.chain.head(), witness.as_ref());
                    point.left_out += scope.retain(
                        envelope,
                        link,
                        payload.as_ref(),
                        &mut budget,
                        &self.context.signatures,
                        EndExtent::kept(&item.prefix, self.span_in_flight),
                    )?;
                } else if let Some(state) = item.elided_opener() {
                    if let Some(previous) = scope.take() {
                        previous.project_progress(&mut budget.output, None);
                        budget
                            .output
                            .uncommitted_tail(previous.ordinal, &previous.chain);
                        budget.visibility.settle(&previous.authentication);
                        previous
                            .storage
                            .findings()
                            .into_iter()
                            .flatten()
                            .for_each(&mut |f| budget.output.storage(f));
                    }
                    budget.skipped_registry = state.registry();
                    (budget.output.deliver)(EndEvent::Opener(SegmentOpener::skipped(
                        next_ordinal,
                        (item.prefix.start(), item.prefix.end() - item.prefix.start()),
                        state,
                        item.prefix.bytes(),
                    )));
                    next_ordinal += 1;
                } else if let Some((scope, claim)) = scope
                    .as_mut()
                    .and_then(|s| item.storage_claim(s.registry).map(|claim| (s, claim)))
                {
                    let prefix = &item.prefix;
                    scope.storage.hint(
                        prefix.start(),
                        prefix.end() - prefix.start(),
                        claim,
                        &mut |f| budget.output.storage(f),
                    )?;
                    scope.next_position += 1;
                } else if let Some(scope) = &mut scope {
                    let extent = EndExtent::kept(&item.prefix, self.span_in_flight);
                    let classification = Item::classify_prefix(item.prefix.bytes(), scope.registry);
                    scope.opaque(
                        extent,
                        Item::prefix_names_closing_hint(item.prefix.bytes()),
                        opaque_classification(classification)?,
                        &mut budget.output,
                    )?;
                    point.left_out += 1;
                } else {
                    point.left_out += u64::from(next_ordinal != 0);
                }
            }
            FailedFrame::BrokenLink => {
                if let Some(scope) = &mut scope {
                    point.left_out += scope.settle_pending(
                        self.pending.as_ref(),
                        self.previous.as_ref(),
                        None,
                        &mut budget,
                        &self.context.signatures,
                    )?;
                }
            }
        }
        if let Some(mut bytes) = held {
            let mut past = self.item_past.clone();
            let mut offset = loss.held.start();
            let (mut item, mut damaged) = (first_item, first_damaged);
            while let Some(current) = item {
                let length = current.bytes().len();
                let extent = EndExtent {
                    offset,
                    length: length as u64,
                    bytes: Some(current.bytes()),
                    staged: None,
                };
                offset += length as u64;
                bytes = &bytes[length..];
                (item, damaged) = observed_item(bytes)?;
                let witness = item
                    .map(Item::frame)
                    .transpose()
                    .map_err(ReadFailure::Framing)?
                    .flatten();
                let envelope = current.frame().map_err(ReadFailure::Framing)?;
                point.left_out += self.retain_end_item(
                    (&mut scope, &mut next_ordinal),
                    (current, envelope),
                    witness.as_ref(),
                    None,
                    &mut budget,
                    (extent, &past),
                )?;
                past.update(current.bytes());
            }
            if point.end && self.stop.is_none() {
                let length = bytes.len() as u64;
                point.tail = (length != 0).then_some(if damaged {
                    Tail::Undelimitable { offset, length }
                } else {
                    Tail::Torn { offset, length }
                });
            }
        }
        point.segment_count = next_ordinal;
        point.segment_end = (next_ordinal != 0)
            .then(|| segment_end_at(point.tail, loss.run.last_complete_boundary()));
        if let Some(record) = scope
            .as_ref()
            .map(|s| s.seals.project_pending())
            .transpose()?
            .flatten()
        {
            point.left_out += 1;
            (budget.output.deliver)(EndEvent::Frame(record));
        }
        point.left_out += point.tail.map_or(0, Tail::left_out);
        point.visibility = budget
            .visibility
            .finish_with(scope.as_ref().map(|scope| &scope.authentication));
        point.committed_frames = scope.as_ref().map_or(0, |scope| scope.chain.committed());
        point.uncommitted_tail = scope
            .as_ref()
            .and_then(|scope| scope.chain.tail().map(|tail| (scope.ordinal, tail)));
        point.authentication = scope
            .as_ref()
            .map(|scope| scope.authentication.summary(scope.ordinal));
        point.unprotected_tail = scope
            .as_ref()
            .and_then(|scope| scope.spans.unprotected_tail());
        point.file_end = file_end_at(
            point.tail,
            scope
                .as_ref()
                .map_or(FileEnd::NoCommit, |scope| scope.file_end),
        );
        observation.storage = scope
            .as_ref()
            .map_or([None; 2], |scope| scope.storage.findings());
        if let Some(scope) = scope {
            scope.project_progress(&mut budget.output, None);
        }
        Ok(observation)
    }

    fn retain_end_item(
        &self,
        (scope, next_ordinal): (&mut Option<EndChain<'_>>, &mut u64),
        (item, frame): (Item<'_>, Option<FrameEnvelope<'_>>),
        witness: Option<&FrameEnvelope<'_>>,
        prepared: Option<&PendingPayload>,
        budget: &mut EndBudgets<'_, '_>,
        (extent, past): (EndExtent<'_>, &RecordHasher),
    ) -> Result<u64, ReadFailure> {
        if let Some(frame) = frame {
            if let Some(scope) = scope {
                let link = frame.check_link(scope.chain.head(), witness);
                return scope.retain(
                    frame,
                    link,
                    prepared,
                    budget,
                    &self.context.signatures,
                    extent,
                );
            }
            if *next_ordinal != 0 {
                budget.visibility.observe(
                    frame.read_field(FrameField::FrameType).uint().ok(),
                    budget.skipped_registry,
                );
                return Ok(1);
            }
            return Ok(0);
        }
        let prior_omitted = if let Some(scope) = scope.as_mut() {
            scope.seals.before(
                scope.registry,
                None,
                scope.next_position,
                &mut |record, _| (budget.output.deliver)(EndEvent::Frame(record)),
            )?
        } else {
            0
        };
        let registry = scope
            .as_ref()
            .map_or(NonZeroU64::MAX, |scope| scope.registry);
        let opener = match item.classify(registry) {
            Ok(ItemKind::Header) => Header::decode(item),
            Ok(ItemKind::Resync) => Header::decode_resync(item),
            Ok(kind @ (ItemKind::Offsets | ItemKind::Locator | ItemKind::SnapshotLocator)) => {
                if let Some(scope) = scope {
                    scope
                        .storage
                        .item(extent.offset, item, kind, &mut |f| budget.output.storage(f))?;
                    scope.next_position += 1;
                }
                return Ok(prior_omitted + u64::from(scope.is_none() && *next_ordinal != 0));
            }
            classification => {
                if let Some(scope) = scope {
                    scope.opaque(
                        extent,
                        item.names_closing_hint(),
                        opaque_classification(classification)?,
                        &mut budget.output,
                    )?;
                }
                return Ok(prior_omitted + u64::from(*next_ordinal != 0));
            }
        };
        if let Some(previous) = scope.as_ref() {
            previous.project_progress(&mut budget.output, None);
            budget
                .output
                .uncommitted_tail(previous.ordinal, &previous.chain);
            budget.visibility.settle(&previous.authentication);
            previous
                .storage
                .findings()
                .into_iter()
                .flatten()
                .for_each(&mut |f| budget.output.storage(f));
        }
        budget.skipped_registry = opener.as_ref().ok().map(|header| header.registry_version());
        let ordinal = *next_ordinal;
        *next_ordinal += 1;
        let observation = match opener {
            Ok(header) => SegmentOpener::read(
                ordinal,
                (extent.offset, extent.length),
                header,
                scope.as_ref().map(|s| (*s.chain.head(), s.lineage_ordinal)),
                Resynchronization::read(
                    header,
                    extent.offset,
                    ResyncReach::Walked,
                    (past, self.origin == 0),
                    self.limits.payload.decoded_bytes_per_read,
                ),
            ),
            Err(cause) => SegmentOpener::skipped(
                ordinal,
                (extent.offset, extent.length),
                OpenerState::Unreadable(cause),
                item.bytes(),
            ),
        };
        (budget.output.deliver)(EndEvent::Opener(observation));
        *scope = if let Ok(header) = opener
            && let Some(opener) = header.identifier()
        {
            let stream = header.profile().is_some_and(is_stream);
            let mut spans =
                SpanHistory::new(self.limits.payload.stored_bytes_per_frame, extent.length);
            extent.record(&mut spans, true)?;
            Some(EndChain {
                seals: Seals::new(header.canonical().map(|_| (extent.offset, extent.length))),
                chain: Chain::new(opener),
                lineage_ordinal: header.lineage().map(|lineage| lineage.ordinal.get()),
                registry: header.registry_version(),
                ordinal,
                next_position: 1,
                opener,
                authentication: AuthenticationProgress::new(opener),
                parity: ParityHistory::new(opener),
                preceding_parity: None,
                content_stopped: false,
                content: Content::new(ordinal, header.registry_version()),
                spans,
                file_end: FileEnd::NoCommit,
                storage: Storage::new(extent.length, stream)?,
                cadence: stream.then(Cadence::default),
                profile_parity: stream.then(ParityCadence::default),
            })
        } else {
            None
        };
        Ok(prior_omitted)
    }

    fn probe_end_run(
        &self,
        run: &CompleteRun,
        (failed, failed_past, preceding): (&KeptPrefix, &RecordHasher, Option<&KeptItem>),
        following: &KeptPrefix,
        previous_heals: bool,
        budget: &mut PayloadBudget,
        output: &mut EndOutput<'_>,
    ) -> Result<Option<EndRecovery>, ReadFailure> {
        let read_failure = self
            .stop
            .filter(|tail| matches!(tail, Tail::ReadFailed { .. }));
        let end = output.end && read_failure.is_none();
        let terminal = end || read_failure.is_some();
        let Some((failed_bytes, (after, cutoff))) = failed
            .whole()
            .zip(projection_suffix(run, following, terminal))
        else {
            return Ok(None);
        };
        let (start, before, past) =
            self.scan_prefix(failed, failed_past, preceding, previous_heals);
        match scan_result_run(
            run,
            (start, [before, failed_bytes, after], past),
            cutoff,
            terminal,
            budget,
        ) {
            Ok((_, None)) => Ok(None),
            Err(ScanError::Capacity { at, count }) => {
                let refusal = if self.complete_loss.is_some() {
                    self.placed_complete_recovery_refusal(failed, at, count)
                } else {
                    self.placed_recovery_refusal(failed.start(), at, count)
                };
                if let Some(refusal) = refusal {
                    (output.deliver)(EndEvent::SegmentRecoveryRefusal(refusal));
                }
                Ok(Some(EndRecovery {
                    finding: RecoveryFinding::Capacity { offset: at, count },
                    projection: None,
                }))
            }
            Err(ScanError::Reserve(cause)) => Err(cause.into()),
            Err(ScanError::Frame(cause)) => Err(ReadFailure::Framing(cause)),
            Ok((at, Some(recovered))) => {
                let encoded = &recovered.bytes[..recovered.length];
                let item = Item::first(encoded)
                    .map_err(ReadFailure::Framing)?
                    .ok_or(ReadFailure::Empty)?;
                let header = Header::decode_resync(item).map_err(ReadFailure::Wire)?;
                let resync = Resynchronization::read(
                    header,
                    recovered.start,
                    ResyncReach::Scanned,
                    (&recovered.past, self.origin == 0),
                    self.limits.payload.decoded_bytes_per_read,
                )
                .ok_or(ReadFailure::MissingContent)?;
                let offset = failed.start();
                let length = recovered.start.saturating_sub(offset);
                let damage = recovery_damage(failed_bytes, offset, length)?;
                let opener = recovered.start;
                let mut projection = Stream::with_shared_signatures(
                    self.limits,
                    Arc::clone(&self.context.signatures),
                    self.context.sealing,
                    self.context.decode_errors,
                );
                projection.origin = self.origin;
                projection.context.failures = self.context.failures.try_clone()?;
                projection.context.payload = budget.clone();
                projection.context.formed = self.context.formed.clone();
                projection.context.values = self.context.values.suffix();
                projection.observed = self.limits.items - run.remaining_items();
                projection.next_ordinal = self.next_ordinal;
                projection.left_out = self.left_out;
                projection.context.visibility = self.context.visibility;
                let mut previous = self.previous_link();
                if let Some(segment) = &self.segment {
                    let retains_pending = self.pending.is_some()
                        && self
                            .previous
                            .as_ref()
                            .is_some_and(|previous| previous.prefix.start() < failed.start());
                    let storage = if retains_pending {
                        let mut scope = segment.end_chain()?;
                        let mut end = EndBudgets {
                            sealing: self.context.sealing,
                            failures: projection.context.failures.try_clone()?,
                            payload: &mut projection.context.payload,
                            decode_errors: projection.context.decode_errors,
                            formed: projection.context.formed.clone(),
                            values: self.context.values.suffix(),
                            visibility: projection.context.visibility,
                            skipped_registry: None,
                            output: output.nested(true),
                        };
                        projection.left_out += scope.settle_pending(
                            self.pending.as_ref(),
                            self.previous.as_ref(),
                            None,
                            &mut end,
                            &self.context.signatures,
                        )?;
                        projection.context.failures = end.failures;
                        projection.context.formed = end.formed;
                        projection.context.values = end.values;
                        projection.context.visibility = end.visibility;
                        projection.context.visibility.settle(&scope.authentication);
                        previous = Some((*scope.chain.head(), scope.lineage_ordinal));
                        scope.project_progress(output, damage);
                        output.uncommitted_tail(scope.ordinal, &scope.chain);
                        scope.storage.findings()
                    } else {
                        (output.deliver)(EndEvent::SegmentProgress(segment.progress(damage)));
                        if let Some(finding) = segment
                            .cadence
                            .and_then(|cadence| cadence.finding(segment.ordinal))
                        {
                            (output.deliver)(EndEvent::Profile(finding));
                        }
                        projection
                            .context
                            .visibility
                            .settle(&segment.authentication);
                        output.uncommitted_tail(segment.ordinal, &segment.chain);
                        segment.storage.findings()
                    };
                    storage
                        .into_iter()
                        .flatten()
                        .filter(|finding| finding.offset < opener)
                        .for_each(|f| output.storage(f));
                }
                let mut project = |event: Event<'_>| match event {
                    Event::Sealing(notice) => (output.deliver)(EndEvent::Sealing(notice)),
                    Event::Profile(finding) => (output.deliver)(EndEvent::Profile(finding)),
                    Event::Opener(opener) => (output.deliver)(EndEvent::Opener(opener)),
                    Event::SegmentClosed(progress) => {
                        (output.deliver)(EndEvent::SegmentProgress(progress));
                    }

                    Event::Fold(frame) => (output.deliver)(EndEvent::Frame(frame)),
                    Event::Storage { finding, .. } => output.storage(finding),
                    Event::UncommittedTail { segment, tail } => {
                        (output.deliver)(EndEvent::UncommittedTail(segment, tail));
                    }
                    Event::ItemFinding(item) => (output.deliver)(EndEvent::ItemFinding(item)),
                    Event::SegmentRecoveryRefusal(refusal) => {
                        (output.deliver)(EndEvent::SegmentRecoveryRefusal(refusal));
                    }

                    _ => {}
                };
                projection.resume(offset, damage, recovered, previous, &mut project)?;
                for (start, bytes) in [
                    (start, before),
                    (offset, failed_bytes),
                    (following.start(), after),
                ] {
                    let skip = at.saturating_sub(start).min(bytes.len() as u64) as usize;
                    projection.consume(&bytes[skip..], &mut project)?;
                }
                projection.project_recovered_suffix(end, read_failure.is_some(), &mut project)?;
                let limit_before_failure = if let Some(failure) = read_failure {
                    projection.stop.replace(failure)
                } else {
                    None
                };
                let mut observation = projection.retained_observation(
                    end,
                    &mut projection.context.payload.clone(),
                    output,
                )?;
                // The report can describe an earlier boundary after private replay.
                // Its input position still includes the in-flight bytes.
                if !terminal {
                    observation.point.position = following.end();
                }
                // The recovered walk can hit its item limit inside the bytes
                // already received. The source failure still names its request.
                if let Some(limit) = limit_before_failure {
                    observation.point.damage_before_failure = Some(limit);
                }
                Ok(Some(EndRecovery {
                    finding: RecoveryFinding::Recovered {
                        opener,
                        damage,
                        resync,
                    },
                    projection: Some(observation),
                }))
            }
        }
    }

    // Reuse the same private stream for each further recovery. Its values
    // overlay continues to borrow the original stream's settled values.
    // Starting another private stream here would retain a stack of overlays.
    fn project_recovered_suffix(
        &mut self,
        end: bool,
        read_failed: bool,
        emit: &mut impl FnMut(Event<'_>),
    ) -> Result<(), ReadFailure> {
        loop {
            // A recovery applied here queues the bytes that follow it; read
            // them before projecting again, so recovered frames and any
            // opener among them reach the projection.
            self.consume(&[], emit)?;
            if self.stop.is_some() || self.lost.is_some() || self.legacy.is_some() {
                break;
            }
            let Some(loss) = &self.complete_loss else {
                if ((end || read_failed) && self.project_pending_recovery(emit)?)
                    || (end && self.project_incomplete_recovery(emit)?)
                {
                    continue;
                }
                break;
            };
            let mut budget = self.context.payload.clone();
            let (failed, failed_past, preceding) = self.complete_loss_prefix(loss);
            let following = if loss.run.needs_witness() {
                &self.input.prefix
            } else {
                &loss.held
            };
            let terminal = end || read_failed;
            let Some((failed_bytes, (after, cutoff))) = failed
                .whole()
                .zip(projection_suffix(&loss.run, following, terminal))
            else {
                break;
            };
            let (start, before, past) =
                self.scan_prefix(failed, failed_past, preceding, loss.previous_heals);
            match scan_result_run(
                &loss.run,
                (start, [before, failed_bytes, after], past),
                cutoff,
                terminal,
                &mut budget,
            ) {
                Ok((at, Some(recovered))) => {
                    if cutoff < following.end() {
                        // Replay only through the boundary reported by this private stream.
                        self.input.reset(cutoff);
                    }
                    let loss = self
                        .complete_loss
                        .take()
                        .expect("the scan found a recovery");
                    self.context.payload = budget;
                    self.apply_complete_recovery(loss, start, at, recovered, emit)?;
                }
                Ok((_, None)) => {
                    self.context.payload = budget;
                    break;
                }
                Err(ScanError::Capacity { at, count }) => {
                    if let Some(refusal) = self.placed_complete_recovery_refusal(failed, at, count)
                    {
                        emit(Event::SegmentRecoveryRefusal(refusal));
                    }
                    self.context.payload = budget;
                    break;
                }
                Err(ScanError::Reserve(cause)) => return Err(cause.into()),
                Err(ScanError::Frame(cause)) => return Err(ReadFailure::Framing(cause)),
            }
        }
        Ok(())
    }

    fn project_pending_recovery(
        &mut self,
        emit: &mut impl FnMut(Event<'_>),
    ) -> Result<bool, ReadFailure> {
        let Some(pending) = self.pending.as_ref().filter(|frame| !frame.framing_decided) else {
            return Ok(false);
        };
        // A pending frame without a witness fails at declared end or a
        // failed read. It is the first framing loss, before any item in flight.
        let last = self.previous.as_ref().expect("the pending frame was last");
        let input = &self.input.prefix;
        let Some((failed, after)) = last.prefix.whole().zip(input.whole()) else {
            return Ok(false);
        };
        let end = input.end();
        let run = CompleteRun::new(last.prefix.end(), self.limits.items - self.observed);
        let offset = last.prefix.start();
        let (start, before, past) =
            self.scan_prefix(&last.prefix, &last.past, pending.before.as_ref(), false);
        let mut budget = self.context.payload.clone();
        let scan = run.scan(start, [before, failed, after], past, &mut budget, Some(end));
        self.context.payload = budget;
        match scan {
            Ok((at, Some(recovered))) => {
                let loss = CompleteLoss {
                    run,
                    frame: FailedFrame::BrokenLink,
                    held: KeptPrefix::new(end, 0),
                    previous_heals: false,
                    witness_span: None,
                };
                self.apply_complete_recovery(loss, start, at, recovered, emit)?;
                Ok(true)
            }
            Ok((_, None)) => Ok(false),
            Err(ScanError::Capacity { at, count }) => {
                if let Some(refusal) = self.placed_recovery_refusal(offset, at, count) {
                    emit(Event::SegmentRecoveryRefusal(refusal));
                }
                Ok(false)
            }
            Err(ScanError::Reserve(cause)) => Err(cause.into()),
            Err(ScanError::Frame(cause)) => Err(ReadFailure::Framing(cause)),
        }
    }

    fn project_incomplete_recovery(
        &mut self,
        emit: &mut impl FnMut(Event<'_>),
    ) -> Result<bool, ReadFailure> {
        let input = &self.input.prefix;
        let offset = input.start();
        if self.context.payload.total_refused() || offset == input.end() {
            return Ok(false);
        }
        let Some(bytes) = input.whole() else {
            return Ok(false);
        };
        let run = CompleteRun::new(input.end(), self.limits.items - self.observed);
        let preceding = self.previous.as_ref().filter(|_| self.pending.is_none());
        let (start, before, past) = self.scan_prefix(input, &self.item_past, preceding, false);
        let mut budget = self.context.payload.clone();
        let accepted = match run.scan(start, [before, bytes], past, &mut budget, Some(input.end()))
        {
            Ok((at, Some(recovered))) => Some((
                at,
                recovery_damage(bytes, offset, recovered.start.saturating_sub(offset))?,
                recovered,
            )),
            Ok((_, None)) => None,
            Err(ScanError::Capacity { at, count }) => {
                if let Some(refusal) = self.placed_recovery_refusal(offset, at, count) {
                    emit(Event::SegmentRecoveryRefusal(refusal));
                }
                None
            }
            Err(ScanError::Reserve(cause)) => return Err(cause.into()),
            Err(ScanError::Frame(cause)) => return Err(ReadFailure::Framing(cause)),
        };
        self.context.payload = budget;
        let Some((at, damage, recovered)) = accepted else {
            return Ok(false);
        };
        // The in-flight item never becomes a counted item or a frame.
        self.settle_pending(None, emit)?;
        self.span_in_flight = None;
        let replaced = core::mem::replace(
            &mut self.input,
            InputItem::starting_at(
                offset,
                self.limits.payload.stored_bytes_per_frame,
                self.origin,
            ),
        );
        let preceding = self.previous.take().map(|item| item.prefix);
        self.resume(offset, damage, recovered, self.previous_link(), emit)?;
        self.replay_recovery_prefix(start, at, [preceding, Some(replaced.prefix)])?;
        Ok(true)
    }

    fn complete_loss_prefix<'a>(
        &'a self,
        loss: &'a CompleteLoss,
    ) -> (&'a KeptPrefix, &'a RecordHasher, Option<&'a KeptItem>) {
        match &loss.frame {
            FailedFrame::New(failed) => (&failed.item.prefix, &failed.past, self.previous.as_ref()),
            FailedFrame::BrokenLink => {
                let last = self.previous.as_ref().expect("the pending frame was last");
                (
                    &last.prefix,
                    &last.past,
                    self.pending
                        .as_ref()
                        .and_then(|pending| pending.before.as_ref()),
                )
            }
        }
    }

    fn scan_prefix<'a>(
        &self,
        failed: &KeptPrefix,
        failed_past: &RecordHasher,
        preceding: Option<&'a KeptItem>,
        previous_heals: bool,
    ) -> (u64, &'a [u8], RecordHasher) {
        let preceding = preceding
            .filter(|item| {
                !item.healed && !previous_heals && item.prefix.end() > self.last_scanned_end
            })
            .and_then(|item| item.prefix.whole().map(|bytes| (item, bytes)));
        if let Some((item, bytes)) = preceding {
            let mut past = item.past.clone();
            past.update(&bytes[..1]);
            (item.prefix.start() + 1, &bytes[1..], past)
        } else {
            (failed.start(), &[], failed_past.clone())
        }
    }

    /// Decode the generation 1 prefix at EOF or source failure.
    ///
    /// If the opener exceeded the retained prefix, use
    /// [`Self::first_generation_graph_from`] with the original input.
    pub fn first_generation_graph(&self, end: bool) -> Result<Option<Graph>, ReadFailure> {
        self.first_generation_graph_from(end, &[])
    }

    /// Decode the generation 1 result using the same immutable bytes supplied
    /// to [`Self::feed`]. Only the observed prefix is read, and only at a
    /// declared end or source failure after a complete legacy opener.
    /// A stream whose first map exceeded the kept prefix needs the original
    /// bytes for this handoff. Until dispatch it retains only the map decision
    /// and its ordinary recovery prefix.
    pub fn first_generation_graph_from(
        &self,
        end: bool,
        original: &[u8],
    ) -> Result<Option<Graph>, ReadFailure> {
        if self.feed_failed {
            return Err(ReadFailure::ForwardStopped);
        }
        if !end && !matches!(self.stop, Some(Tail::ReadFailed { .. })) {
            return Ok(None);
        }
        self.legacy
            .as_ref()
            .map(|legacy| {
                reader::read_with_limits(
                    legacy.bytes(original)?,
                    ReadOptions::new(true, None),
                    GtsReadLimits::DEFAULT,
                )
                .map_err(ReadFailure::FirstGenerationCapacity)
            })
            .transpose()
    }

    /// Consume consecutive bytes and deliver decisions and arrivals in stream order.
    ///
    /// An error ends this stream. The callback may already have received decisions
    /// from the admitted prefix of the chunk.
    pub fn feed(
        &mut self,
        bytes: &[u8],
        mut emit: impl FnMut(Event<'_>),
    ) -> Result<(), ReadFailure> {
        if self.feed_failed {
            return Err(ReadFailure::ForwardStopped);
        }
        let result = self.consume(bytes, &mut emit);
        self.dispatch_stopped = matches!(&result, Err(ReadFailure::Generation(_)));
        self.feed_failed = result.is_err();
        result
    }

    pub(super) const fn stopped_tail(&self) -> Option<Tail> {
        self.stop
    }

    pub(super) const fn has_legacy_input(&self) -> bool {
        self.legacy.is_some()
    }

    pub(super) const fn omit_legacy_bytes(&mut self) {
        self.retain_legacy = false;
    }

    /// Consume consecutive bytes, then every byte that recovery asks to read
    /// again, in stream order.
    ///
    /// Recovery re-reads retained bytes: the bytes held behind a failed item,
    /// the rest of a recovered opener's buffer and the prefixes replayed after
    /// a recovery. Each is queued as a [`Replay`] and read here, before the
    /// bytes that follow it, so a recovery never calls back into the reader.
    /// The call depth is constant for every input; the queue holds the
    /// retained windows that are waiting, each bounded by the read capacity.
    fn consume(
        &mut self,
        bytes: &[u8],
        emit: &mut impl FnMut(Event<'_>),
    ) -> Result<(), ReadFailure> {
        let mut rest = bytes;
        loop {
            self.promote_fresh()?;
            if let Some(mut job) = self.replays.pop() {
                let left = self.consume_step(&job.bytes[job.at..], emit)?.len();
                job.at = job.bytes.len() - left;
                if job.at < job.bytes.len() {
                    // The slot the pop freed holds it again.
                    self.replays.push(job);
                }
            } else if rest.is_empty() {
                return Ok(());
            } else {
                rest = self.consume_step(rest, emit)?;
            }
        }
    }

    /// Queue `bytes` from offset `at` to be read before everything that
    /// follows the current step. Queued bytes are read in the order queued.
    fn defer(&mut self, bytes: Vec<u8>, at: usize) -> Result<(), ReadFailure> {
        if at < bytes.len() {
            self.fresh.try_reserve(1)?;
            self.fresh.push(Replay { bytes, at });
        }
        Ok(())
    }

    fn defer_copy(&mut self, bytes: &[u8]) -> Result<(), ReadFailure> {
        let mut copy = Vec::new();
        copy.try_reserve_exact(bytes.len())?;
        copy.extend_from_slice(bytes);
        self.defer(copy, 0)
    }

    /// Put the work queued by the last step on top of the waiting work, so the
    /// first one queued is read first.
    fn promote_fresh(&mut self) -> Result<(), ReadFailure> {
        self.replays.try_reserve(self.fresh.len())?;
        while let Some(job) = self.fresh.pop() {
            self.replays.push(job);
        }
        Ok(())
    }

    /// Read `bytes` until they are used up or a step queued work that must be
    /// read first. The bytes not yet read are returned.
    fn consume_step<'a>(
        &mut self,
        mut bytes: &'a [u8],
        emit: &mut impl FnMut(Event<'_>),
    ) -> Result<&'a [u8], ReadFailure> {
        while !bytes.is_empty() && self.fresh.is_empty() {
            if matches!(self.stop, Some(Tail::ReadFailed { .. })) {
                return Ok(&bytes[bytes.len()..]);
            }
            if let Some(legacy) = &mut self.legacy {
                legacy.append(bytes)?;
                return Ok(&bytes[bytes.len()..]);
            }
            if self.lost.is_some() {
                bytes = self.scan(bytes, emit)?;
                continue;
            }
            if self.complete_loss.is_some() {
                bytes = self.hold_after_failure(bytes, emit)?;
                continue;
            }
            if self.observed == self.limits.items {
                let count = self.limits.items.saturating_add(1);
                let length = bytes.len() as u64;
                self.stop = Some(match self.stop {
                    Some(Tail::ItemCount {
                        offset,
                        length: old,
                        ..
                    }) => Tail::ItemCount {
                        offset,
                        count,
                        length: old.saturating_add(length),
                    },
                    None => Tail::ItemCount {
                        offset: self.input.prefix.start(),
                        length,
                        count,
                    },
                    Some(other) => other,
                });
                return Ok(&bytes[bytes.len()..]);
            }
            let predecessors = || {
                self.segment
                    .as_ref()
                    .map_or(([0; DIGEST_LENGTH], None), |segment| {
                        segment.chain.next_predecessors()
                    })
            };
            let before = self.input.prefix.end();
            let lengths = self.segment.as_ref().map(|segment| Lengths {
                settled: segment.storage.lengths(),
                held: [self.pending_item_length(), None],
            });
            let step = self
                .input
                .receive_with_lengths(bytes, predecessors, lengths)?;
            let consumed = match &step {
                InputStep::InFlight => bytes.len(),
                InputStep::Lost(count, _) | InputStep::Complete(count) => *count,
            };
            let restart =
                self.hash_received(&bytes[..consumed], matches!(step, InputStep::Lost(..)));
            if !matches!(step, InputStep::Lost(..)) {
                self.record_oversized_span(before, &bytes[..consumed])?;
            }
            match step {
                InputStep::InFlight => return Ok(&bytes[bytes.len()..]),
                InputStep::Lost(_, error) if matches!(error.kind(), DecodeErrorKind::TooLong) => {
                    return Err(ReadFailure::Framing(error));
                }
                InputStep::Lost(consumed, _) => {
                    self.begin_loss(restart.as_ref(), emit)?;
                    bytes = &bytes[consumed..];
                }
                InputStep::Complete(consumed) => {
                    self.observed += 1;
                    let end = self.input.prefix.end();
                    let item = core::mem::replace(
                        &mut self.input,
                        InputItem::starting_at(
                            end,
                            self.limits.payload.stored_bytes_per_frame,
                            self.origin,
                        ),
                    );
                    let past = core::mem::replace(&mut self.item_past, self.past.clone());
                    self.accept_complete(item, past, emit)?;
                    bytes = &bytes[consumed..];
                }
            }
        }
        Ok(bytes)
    }

    fn record_oversized_span(&mut self, before: u64, bytes: &[u8]) -> Result<(), ReadFailure> {
        let Some(segment) = &mut self.segment else {
            return Ok(());
        };
        let spans = &mut segment.spans;
        if self.span_in_flight.is_some() {
            spans.advance(bytes)?;
            return Ok(());
        }
        let Some(inclusion) = self.input.oversized_span(segment.registry) else {
            return Ok(());
        };
        // A nontransparent witness makes the previous item's waiting spans
        // unreachable by parity. Mark its shard failures when its link settles.
        if let Some(pending) = &mut self.pending {
            let previous = self.previous.as_ref().expect("the pending frame is last");
            pending.record_span(previous, spans)?;
        }
        self.span_in_flight = self
            .input
            .advance_oversized_span(spans, inclusion, before, bytes)?;
        Ok(())
    }

    fn hash_received<'a>(
        &mut self,
        bytes: &'a [u8],
        lost: bool,
    ) -> Option<(&'a [u8], RecordHasher)> {
        if lost
            && self.input.prefix.whole().is_none()
            && let Some((fault, before)) = bytes.split_last()
        {
            let fault = core::slice::from_ref(fault);
            self.past.update(before);
            let seed = self.past.clone();
            self.past.update(fault);
            return Some((fault, seed));
        }
        self.past.update(bytes);
        None
    }

    fn begin_loss(
        &mut self,
        restart: Option<&(&[u8], RecordHasher)>,
        emit: &mut impl FnMut(Event<'_>),
    ) -> Result<(), ReadFailure> {
        self.span_in_flight = None;
        let end = self.input.prefix.end();
        let item = core::mem::replace(
            &mut self.input,
            InputItem::starting_at(end, self.limits.payload.stored_bytes_per_frame, self.origin),
        );
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| !pending.framing_decided)
            && item.prefix.whole().is_some()
        {
            return self.hold_broken_witness(item.prefix, self.item_past.clone(), false, emit);
        }
        self.settle_pending(None, emit)?;
        self.begin_region(&item.prefix, restart, emit)
    }

    fn begin_region(
        &mut self,
        prefix: &KeptPrefix,
        restart: Option<&(&[u8], RecordHasher)>,
        emit: &mut impl FnMut(Event<'_>),
    ) -> Result<(), ReadFailure> {
        self.observed += 1;
        let offset = prefix.start();
        let end = prefix.end();
        let whole = prefix.whole();
        let initial = whole.or_else(|| restart.map(|(bytes, _)| *bytes));
        let previous = self.previous.take();
        let preceding = previous
            .as_ref()
            .filter(|last| {
                !last.healed && whole.is_some() && last.prefix.end() > self.last_scanned_end
            })
            .and_then(|last| {
                last.prefix.whole().map(|bytes| {
                    let mut past = last.past.clone();
                    past.update(&bytes[..1]);
                    (last.prefix.start() + 1, &bytes[1..], past)
                })
            });
        let start = preceding.as_ref().map_or_else(
            || initial.map_or(end, |bytes| end - bytes.len() as u64),
            |(start, _, _)| *start,
        );
        let scanner = (self.observed < self.limits.items && !self.context.payload.total_refused())
            .then(|| {
                let past = if let Some((_, _, past)) = &preceding {
                    past
                } else if whole.is_some() {
                    &self.item_past
                } else if let Some((_, past)) = restart {
                    past
                } else {
                    &self.past
                };
                Scanner::new(start, past.clone())
            });
        self.lost = Some(try_boxed(LostRun {
            offset,
            malformed_end: end,
            end: start,
            scanner,
        })?);
        if let Some((_, before, _)) = preceding {
            let remaining = self.scan(before, emit)?;
            self.defer_copy(remaining)?;
        }
        if let Some(initial) = initial {
            self.defer_copy(initial)?;
        }
        Ok(())
    }

    fn placed_complete_recovery_refusal(
        &self,
        failed: &KeptPrefix,
        offset: u64,
        count: u64,
    ) -> Option<SegmentRecoveryRefusal> {
        if self.next_ordinal == 0
            && failed.start() == self.origin
            && Item::opener_generation_prefix(failed.bytes()) == Some(Generation::Second)
        {
            // The complete recognized opener still defines a segment when no
            // candidate can be admitted. The refused candidate is inside it.
            return Some(SegmentRecoveryRefusal {
                segment: 0,
                position: 0,
                offset,
                count,
            });
        }
        self.placed_recovery_refusal(failed.start(), offset, count)
    }

    fn placed_recovery_refusal(
        &self,
        failed_start: u64,
        offset: u64,
        count: u64,
    ) -> Option<SegmentRecoveryRefusal> {
        let segment = self.next_ordinal.checked_sub(1)?;
        let position = if let Some(current) = &self.segment {
            let pending_precedes = self.pending.is_some()
                && self
                    .previous
                    .as_ref()
                    .is_some_and(|item| item.prefix.start() < failed_start);
            current.next_position + u64::from(pending_precedes)
        } else {
            self.skipped_items?
        };
        Some(SegmentRecoveryRefusal {
            segment,
            position: position - u64::from(offset < failed_start),
            offset,
            count,
        })
    }

    fn scan<'a>(
        &mut self,
        bytes: &'a [u8],
        emit: &mut impl FnMut(Event<'_>),
    ) -> Result<&'a [u8], ReadFailure> {
        let run = self
            .lost
            .as_mut()
            .expect("only undelimitable bytes enter recovery");
        let mut refused = None;
        let (consumed, recovered) = if let Some(scanner) = run.scanner.as_mut() {
            match scanner.advance(bytes, &mut self.context.payload) {
                Ok(result) => result,
                Err(ScanError::Reserve(cause)) => return Err(cause.into()),
                Err(ScanError::Frame(cause)) => return Err(ReadFailure::Framing(cause)),
                Err(ScanError::Capacity { at, count }) => {
                    if self.next_ordinal == 0 {
                        self.initial_recovery_refusal = Some((at, count));
                    }
                    emit(Event::RecoveryCapacity { offset: at, count });
                    run.scanner = None;
                    refused = Some((run.offset, at, count));
                    (bytes.len(), None)
                }
            }
        } else {
            (bytes.len(), None)
        };
        run.end += consumed as u64;
        if let Some(recovered) = recovered {
            let damaged_start = run.offset;
            let malformed_end = run.malformed_end;
            self.lost = None;
            let length = recovered.start.saturating_sub(damaged_start);
            let offset = damaged_start;
            let damage = (length != 0).then_some(if recovered.start < malformed_end {
                Tail::Torn { offset, length }
            } else {
                Tail::Undelimitable { offset, length }
            });
            self.resume(damaged_start, damage, recovered, self.previous_link(), emit)?;
        }
        if let Some((failed_start, at, count)) = refused
            && let Some(refusal) = self.placed_recovery_refusal(failed_start, at, count)
        {
            emit(Event::SegmentRecoveryRefusal(refusal));
        }
        Ok(&bytes[consumed..])
    }

    fn resume(
        &mut self,
        damaged_start: u64,
        damage: Option<Tail>,
        recovered: Recovered,
        previous: Option<(Digest, Option<u64>)>,
        emit: &mut impl FnMut(Event<'_>),
    ) -> Result<(), ReadFailure> {
        let Recovered {
            start,
            length,
            bytes,
            past,
        } = recovered;
        let encoded_opener = &bytes[..length];
        let item = Item::first(encoded_opener)
            .map_err(ReadFailure::Framing)?
            .ok_or(ReadFailure::Empty)?;
        let opener = Header::decode_resync(item).map_err(ReadFailure::Wire)?;
        self.observed += 1;
        self.left_out += u64::from(start > damaged_start);
        self.input = InputItem::starting_at(
            start + length as u64,
            self.limits.payload.stored_bytes_per_frame,
            self.origin,
        );
        emit(Event::Recovered {
            damaged_start,
            opener: start,
        });
        let resync = Resynchronization::read(
            opener,
            start,
            ResyncReach::Scanned,
            (&past, self.origin == 0),
            self.limits.payload.decoded_bytes_per_read,
        );
        let mut observation = SegmentOpener::read(
            self.next_ordinal,
            (start, length as u64),
            opener,
            previous,
            resync,
        );
        observation.preceding_damage = damage;
        self.open(opener, encoded_opener, observation, emit)?;
        self.past = past.clone();
        self.past.update(encoded_opener);
        self.item_past = self.past.clone();
        let mut prefix = KeptPrefix::new(start, length as u64);
        prefix.append(encoded_opener)?;
        self.previous = Some(KeptItem {
            prefix,
            healed: false,
            past,
        });
        self.defer(bytes, length)
    }

    fn accept_complete(
        &mut self,
        item: InputItem,
        past: RecordHasher,
        emit: &mut impl FnMut(Event<'_>),
    ) -> Result<(), ReadFailure> {
        if item.prefix.start() == self.origin {
            let generation = item.generation();
            match generation {
                Generation::First => {
                    let length = item.prefix.end();
                    self.legacy = Some(
                        if self.retain_legacy
                            && length <= GtsReadLimits::DEFAULT.encoded_input_bytes as u64
                            && item.prefix.whole().is_some()
                        {
                            LegacyInput::Retained(item.prefix.into_bytes())
                        } else {
                            LegacyInput::OriginalRequired(length)
                        },
                    );
                    return Ok(());
                }
                Generation::Unsupported(_) => {
                    self.dispatch_rejection =
                        Some(DispatchRejection::Unsupported(item.prefix.end()));
                    return Err(ReadFailure::Generation(generation));
                }
                Generation::Unrecognized => {
                    self.dispatch_rejection = Some(DispatchRejection::Foreign(item.prefix.end()));
                    if item.prefix.whole().is_none() || self.observed == self.limits.items {
                        return Err(ReadFailure::Generation(generation));
                    }
                    self.hold_failed_item(
                        item,
                        past,
                        None,
                        ProvisionalItem {
                            left_out: 0,
                            file_end: FileEnd::NoCommit,
                        },
                        false,
                    )?;
                    return Ok(());
                }
                Generation::Second => {}
            }
        }
        let envelope = item.frame().and_then(FrameCapture::envelope);
        let mut links = self
            .segment
            .as_ref()
            .map_or_else(AdjacentLinks::default, |segment| {
                segment.chain.preview_links(envelope.as_ref())
            });
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| !pending.framing_decided)
            && links
                .pending
                .is_some_and(|link| link.state == LinkState::Broken)
            && item.prefix.whole().is_some()
        {
            self.observed -= 1;
            return self.hold_broken_witness(item.prefix, past, true, emit);
        }
        if let Some(segment) = &self.segment
            && let Some(capture) = item.frame()
            && let Some(envelope) = envelope
            && self.observed < self.limits.items
        {
            let predecessor = links
                .pending
                .as_ref()
                .and_then(|link| link.effective_identifier.as_ref())
                .unwrap_or_else(|| segment.chain.head());
            let link = links
                .current
                .unwrap_or_else(|| envelope.check_link(predecessor, None));
            let wire = envelope.check_wire_with_link(link, segment.registry);
            if wire.malformed.is_some()
                || wire.parity_envelope_damaged
                || (wire.link.state == LinkState::Broken && !Chain::can_hold(wire.link))
            {
                let stored = capture.stored_check(segment.registry);
                let payload =
                    self.context
                        .decode_errors
                        .checked(envelope.check_decoded_payload(
                            wire.payload,
                            stored,
                            &mut self.context.payload,
                        ))?;
                let payload = PendingPayload::save(payload);
                let kind = wire.kind;
                let mut file_end = segment.file_end;
                record_frame_end(&mut file_end, envelope.transparent(), kind, None, false);
                let provisional = ProvisionalItem {
                    left_out: u64::from(kind != Some(FrameType::Parity)),
                    file_end,
                };
                return self.hold_failed_item(
                    item,
                    past,
                    Some(payload),
                    provisional,
                    links
                        .pending
                        .is_some_and(|link| link.state == LinkState::Healed),
                );
            }
            links.current = Some(link);
        }
        if item.frame().is_none()
            && self.observed < self.limits.items
            && let Some(provisional) = self.nonframe_failure(&item)?
        {
            return self.hold_failed_item(item, past, None, provisional, false);
        }
        self.accept(item, past, None, Some(links), emit)
    }

    fn hold_failed_item(
        &mut self,
        item: InputItem,
        past: RecordHasher,
        payload: Option<PendingPayload>,
        provisional: ProvisionalItem,
        previous_heals: bool,
    ) -> Result<(), ReadFailure> {
        let end = item.prefix.end();
        let failed = try_boxed(FailedItem {
            item,
            past,
            payload,
            provisional,
        })?;
        self.complete_loss = Some(self.complete_run(end, FailedFrame::New(failed), previous_heals));
        Ok(())
    }

    fn nonframe_failure(&self, item: &InputItem) -> Result<Option<ProvisionalItem>, ReadFailure> {
        let (registry, mut file_end) = self
            .segment
            .as_ref()
            .map_or((NonZeroU64::MAX, FileEnd::NoCommit), |segment| {
                (segment.registry, segment.file_end)
            });
        let Some(bytes) = item.prefix.whole() else {
            if let Some(state) = item.elided_opener() {
                return Ok(matches!(state, OpenerState::Unreadable(_)).then_some(
                    ProvisionalItem {
                        left_out: 0,
                        file_end: FileEnd::NoCommit,
                    },
                ));
            }
            if let Some(claim) = item.storage_claim(registry) {
                return Ok(claim.malformed().then_some(ProvisionalItem {
                    left_out: 0,
                    file_end,
                }));
            }
            if Item::classify_prefix(item.prefix.bytes(), registry).is_err() {
                if self.segment.is_some() && !Item::prefix_names_closing_hint(item.prefix.bytes()) {
                    file_end.observe_uncommitted();
                }
                return Ok(Some(ProvisionalItem {
                    left_out: u64::from(self.next_ordinal != 0),
                    file_end,
                }));
            }
            return Ok(None);
        };
        let Some(value) = Item::first(bytes).map_err(ReadFailure::Framing)? else {
            return Ok(None);
        };
        if value
            .passes_framing_test(
                self.segment
                    .as_ref()
                    .map(|segment| (segment.registry, segment.chain.head())),
                None,
            )
            .map_err(ReadFailure::Framing)?
        {
            return Ok(None);
        }
        let left_out = match value.classify(registry) {
            Ok(ItemKind::Header | ItemKind::Resync) => {
                file_end = FileEnd::NoCommit;
                0
            }
            _ if self.skipped_items.is_some() => 1,
            Ok(ItemKind::Offsets | ItemKind::Locator | ItemKind::SnapshotLocator) => 0,
            _ if self.segment.is_some() => {
                if !value.names_closing_hint() {
                    file_end.observe_uncommitted();
                }
                1
            }
            _ => 0,
        };
        Ok(Some(ProvisionalItem { left_out, file_end }))
    }

    fn hold_broken_witness(
        &mut self,
        witness: KeptPrefix,
        past: RecordHasher,
        delimitable: bool,
        emit: &mut impl FnMut(Event<'_>),
    ) -> Result<(), ReadFailure> {
        let end = witness.start();
        self.past = past.clone();
        self.item_past = past;
        self.input.reset(end);
        let mut loss = self.complete_run(end, FailedFrame::BrokenLink, false);
        loss.run.hold_witness(witness.end(), delimitable);
        loss.held = witness;
        if loss.run.decision(false) != RunDecision::Waiting {
            return self.decide_complete_loss(loss, emit);
        }
        self.complete_loss = Some(loss);
        Ok(())
    }

    fn complete_run(&self, end: u64, frame: FailedFrame, previous_heals: bool) -> CompleteLoss {
        let cap = self
            .limits
            .payload
            .stored_bytes_per_frame
            .saturating_add(crate::v2::RESYNC_MAX_BYTES as u64);
        CompleteLoss {
            run: CompleteRun::new(end, self.limits.items - self.observed),
            frame,
            held: KeptPrefix::new(end, cap),
            previous_heals,
            witness_span: None,
        }
    }

    fn hold_after_failure<'a>(
        &mut self,
        bytes: &'a [u8],
        emit: &mut impl FnMut(Event<'_>),
    ) -> Result<&'a [u8], ReadFailure> {
        if self
            .complete_loss
            .as_ref()
            .is_some_and(|loss| loss.run.needs_witness())
        {
            return self.capture_held_witness(bytes, emit);
        }
        let loss = self
            .complete_loss
            .as_mut()
            .expect("the complete run is holding input");
        let consumed = loss.run.advance(bytes).map_err(ReadFailure::Framing)?;
        loss.held.append(&bytes[..consumed])?;
        if loss.run.decision(false) != RunDecision::Waiting {
            let loss = self
                .complete_loss
                .take()
                .expect("the complete run has reached its decision");
            self.decide_complete_loss(loss, emit)?;
        }
        Ok(&bytes[consumed..])
    }

    fn held_witness_predecessors(segment: Option<&Segment>, loss: &CompleteLoss) -> Predecessors {
        let Some(segment) = segment else {
            return ([0; DIGEST_LENGTH], None);
        };
        let FailedFrame::New(failed) = &loss.frame else {
            return segment.chain.next_predecessors();
        };
        let frame = failed.item.frame().and_then(FrameCapture::envelope);
        let links = segment.chain.preview_links(frame.as_ref());
        let predecessor = links
            .pending
            .and_then(|link| link.effective_identifier)
            .unwrap_or_else(|| *segment.chain.head());
        frame.map_or((predecessor, None), |frame| {
            let link = links
                .current
                .unwrap_or_else(|| frame.check_link(&predecessor, None));
            let alternate = if Chain::can_hold(link) {
                link.computed_identifier
            } else {
                None
            };
            (link.effective_identifier.unwrap_or(predecessor), alternate)
        })
    }

    fn pending_item_length(&self) -> Option<u64> {
        self.pending.as_ref()?;
        let item = &self.previous.as_ref()?.prefix;
        Some(item.end() - item.start())
    }

    fn capture_held_witness<'a>(
        &mut self,
        bytes: &'a [u8],
        emit: &mut impl FnMut(Event<'_>),
    ) -> Result<&'a [u8], ReadFailure> {
        let loss = self
            .complete_loss
            .as_ref()
            .expect("the failed item is awaiting a witness");
        let segment = self.segment.as_deref();
        let predecessors = || Self::held_witness_predecessors(segment, loss);
        let before = self.input.prefix.end();
        let lengths = segment.map(|segment| {
            let failed = match &loss.frame {
                FailedFrame::New(failed) => {
                    let item = &failed.item.prefix;
                    Some(item.end() - item.start())
                }
                FailedFrame::BrokenLink => None,
            };
            Lengths {
                settled: segment.storage.lengths(),
                held: [self.pending_item_length(), failed],
            }
        });
        let step = self
            .input
            .receive_with_lengths(bytes, predecessors, lengths)?;
        let (consumed, delimitable) = match step {
            InputStep::InFlight => (bytes.len(), true),
            InputStep::Complete(consumed) => (consumed, true),
            InputStep::Lost(_, cause) if matches!(cause.kind(), DecodeErrorKind::TooLong) => {
                return Err(ReadFailure::Framing(cause));
            }
            InputStep::Lost(consumed, _) => (consumed, false),
        };
        let restart = self.hash_received(&bytes[..consumed], !delimitable);
        if delimitable {
            self.record_held_witness_span(before, &bytes[..consumed])?;
        }
        if matches!(step, InputStep::InFlight) {
            return Ok(&bytes[consumed..]);
        }
        let mut loss = self
            .complete_loss
            .take()
            .expect("the failed item is awaiting a witness");
        let end = self.input.prefix.end();
        let witness = core::mem::replace(
            &mut self.input,
            InputItem::starting_at(end, self.limits.payload.stored_bytes_per_frame, self.origin),
        );
        loss.run.hold_witness(end, delimitable);
        let past = self.item_past.clone();
        if witness.prefix.whole().is_none() {
            match loss.frame {
                FailedFrame::New(failed) => {
                    let FailedItem {
                        item,
                        past,
                        payload,
                        ..
                    } = *failed;
                    self.accept(item, past, payload, None, emit)?;
                }
                FailedFrame::BrokenLink => self.settle_pending(None, emit)?,
            }
            if delimitable {
                self.item_past = self.past.clone();
                self.span_in_flight = loss.witness_span;
                self.observed += 1;
                self.accept_complete(witness, past, emit)?;
            } else {
                self.settle_pending(None, emit)?;
                self.begin_region(&witness.prefix, restart.as_ref(), emit)?;
            }
        } else {
            self.input.reset(witness.prefix.start());
            self.past = past;
            loss.held = witness.prefix;
            if loss.run.decision(false) == RunDecision::Waiting {
                self.complete_loss = Some(loss);
            } else {
                self.decide_complete_loss(loss, emit)?;
            }
        }
        Ok(&bytes[consumed..])
    }

    fn record_held_witness_span(&mut self, before: u64, bytes: &[u8]) -> Result<(), ReadFailure> {
        let loss = self
            .complete_loss
            .as_mut()
            .expect("only a recovery witness is held");
        let Some(segment) = &mut self.segment else {
            return Ok(());
        };
        let spans = &mut segment.spans;
        if loss.witness_span.is_some() {
            spans.advance(bytes)?;
            return Ok(());
        }
        let Some(inclusion) = self.input.oversized_span(segment.registry) else {
            return Ok(());
        };
        let FailedFrame::New(failed) = &loss.frame else {
            return Ok(());
        };
        let item = &failed.item;
        let ordinary = if let Some(envelope) = item.frame().and_then(FrameCapture::envelope) {
            !envelope.transparent()
        } else {
            match Item::classify_prefix(item.prefix.bytes(), segment.registry) {
                Ok(ItemKind::Header | ItemKind::Resync) => return Ok(()),
                Ok(ItemKind::Locator | ItemKind::Offsets | ItemKind::SnapshotLocator) => false,
                _ => true,
            }
        };
        if let Some(pending) = &mut self.pending {
            let previous = self.previous.as_ref().expect("the pending frame is last");
            pending.record_span(previous, spans)?;
        }
        if ordinary && self.span_in_flight.is_none() {
            self.span_in_flight = Some(spans.position());
            spans.begin_item(item.prefix.start());
            spans.advance(item.prefix.whole().ok_or(ReadFailure::MissingContent)?)?;
        }
        loss.witness_span = self
            .input
            .advance_oversized_span(spans, inclusion, before, bytes)?;
        Ok(())
    }

    fn decide_complete_loss(
        &mut self,
        loss: CompleteLoss,
        emit: &mut impl FnMut(Event<'_>),
    ) -> Result<(), ReadFailure> {
        let held = loss.held.whole().ok_or(ReadFailure::MissingContent)?;
        let (failed, failed_past, preceding) = self.complete_loss_prefix(&loss);
        let failed_end = failed.end();
        let (start, before, past) =
            self.scan_prefix(failed, failed_past, preceding, loss.previous_heals);
        // The kept prefixes borrow only retained input, not the active ledger.
        let mut budget = self.context.payload.clone();
        let scan = failed.whole().map(|failed| {
            loss.run
                .scan(start, [before, failed, held], past, &mut budget, None)
        });
        match scan {
            Some(Ok((at, Some(recovered)))) => {
                self.context.payload = budget;
                return self.apply_complete_recovery(loss, start, at, recovered, emit);
            }
            Some(Err(ScanError::Capacity { at, count })) => {
                let refusal = self.placed_complete_recovery_refusal(failed, at, count);
                if let Some(refusal) = refusal {
                    emit(Event::SegmentRecoveryRefusal(refusal));
                } else if self.next_ordinal == 0 {
                    self.initial_recovery_refusal = Some((at, count));
                }
                emit(Event::RecoveryCapacity { offset: at, count });
            }
            Some(Err(ScanError::Reserve(cause))) => return Err(cause.into()),
            Some(Err(ScanError::Frame(cause))) => return Err(ReadFailure::Framing(cause)),
            Some(Ok((at, None))) if at > start => self.last_scanned_end = failed_end,
            _ => {}
        }
        self.context.payload = budget;
        match loss.frame {
            FailedFrame::New(failed) => {
                let FailedItem {
                    item,
                    past,
                    payload,
                    ..
                } = *failed;
                self.accept(item, past, payload, None, emit)?;
            }
            FailedFrame::BrokenLink => self.settle_pending(None, emit)?,
        }
        self.defer(loss.held.into_bytes(), 0)
    }

    fn apply_complete_recovery(
        &mut self,
        loss: CompleteLoss,
        start: u64,
        at: u64,
        recovered: Recovered,
        emit: &mut impl FnMut(Event<'_>),
    ) -> Result<(), ReadFailure> {
        let held = if loss.run.needs_witness() {
            // A result projection can regard the retained witness prefix as
            // its input end. The permanent reader always has a full witness.
            let end = self.input.prefix.end();
            core::mem::replace(
                &mut self.input,
                InputItem::starting_at(
                    end,
                    self.limits.payload.stored_bytes_per_frame,
                    self.origin,
                ),
            )
            .prefix
        } else {
            loss.held
        };
        let (previous, failed) = match loss.frame {
            FailedFrame::New(failed) => {
                self.settle_pending(None, emit)?;
                (self.previous.take(), failed.item.prefix)
            }
            FailedFrame::BrokenLink => {
                let pending = self.pending.take().expect("the failed frame was pending");
                let segment = self
                    .segment
                    .as_mut()
                    .expect("a pending frame belongs to a segment");
                segment.chain.decide(None);
                let last = self.previous.take().expect("the pending frame was last");
                (pending.before, last.prefix)
            }
        };
        self.span_in_flight = None;
        self.observed = self.limits.items - loss.run.remaining_items();
        let failed_start = failed.start();
        let length = recovered.start.saturating_sub(failed_start);
        // A candidate strictly inside this complete CBOR item leaves a
        // proper prefix of the item before it. That prefix is torn.
        let damage = (length != 0).then_some(Tail::Torn {
            offset: failed_start,
            length,
        });
        self.resume(failed_start, damage, recovered, self.previous_link(), emit)?;
        self.replay_recovery_prefix(
            start,
            at,
            [
                previous.map(|previous| previous.prefix),
                Some(failed),
                Some(held),
            ],
        )
    }

    fn replay_recovery_prefix(
        &mut self,
        start: u64,
        at: u64,
        prefixes: impl IntoIterator<Item = Option<KeptPrefix>>,
    ) -> Result<(), ReadFailure> {
        for prefix in prefixes
            .into_iter()
            .flatten()
            .filter(|prefix| prefix.end() > start)
        {
            let length = prefix.whole().ok_or(ReadFailure::MissingContent)?.len();
            let skip = at.saturating_sub(prefix.start()).min(length as u64) as usize;
            self.defer(prefix.into_bytes(), skip)?;
        }
        Ok(())
    }

    fn accept(
        &mut self,
        item: InputItem,
        past: RecordHasher,
        prepared: Option<PendingPayload>,
        links: Option<AdjacentLinks>,
        emit: &mut impl FnMut(Event<'_>),
    ) -> Result<(), ReadFailure> {
        if item.prefix.start() == self.origin
            && Item::opener_generation_prefix(item.prefix.bytes()) != Some(Generation::Second)
        {
            return Err(ReadFailure::Generation(Generation::Unrecognized));
        }
        let storage_claim = item.storage_claim(
            self.segment
                .as_ref()
                .map_or(NonZeroU64::MAX, |s| s.registry),
        );
        let header = item.elided_opener();
        let (prefix, capture) = item.into_parts();
        let envelope = capture.as_deref().and_then(FrameCapture::envelope);
        let links = links.unwrap_or_else(|| {
            self.segment
                .as_ref()
                .map_or_else(AdjacentLinks::default, |segment| {
                    segment.chain.preview_links(envelope.as_ref())
                })
        });
        self.settle_pending(links.pending, emit)?;
        self.settle_keys(envelope.as_ref(), emit)?;
        let span_start = self.span_in_flight.take();
        if let Some(envelope) = envelope {
            if let Some(items) = &mut self.skipped_items {
                *items += 1;
                self.left_out += 1;
                self.context.visibility.observe(
                    envelope.read_field(FrameField::FrameType).uint().ok(),
                    self.skipped_registry,
                );
                self.previous = Some(KeptItem {
                    prefix,
                    healed: false,
                    past,
                });
                return Ok(());
            }
            let segment = self.segment.as_mut().ok_or(ReadFailure::MissingContent)?;
            let position = segment.next_position;
            let provisional = links
                .current
                .unwrap_or_else(|| segment.chain.inspect(&envelope));
            let stored = capture
                .as_ref()
                .and_then(|capture| capture.stored_check(segment.registry));
            if self.observed < self.limits.items && segment.chain.hold(provisional) {
                let framing_decided = prepared.is_some();
                let payload = match prepared {
                    Some(payload) => payload,
                    None => PendingPayload::save(self.context.decode_errors.checked(
                        envelope.check_decoded_payload(
                            envelope.payload_wire(segment.registry),
                            stored,
                            &mut self.context.payload,
                        ),
                    )?),
                };
                emit(Event::Provisional {
                    segment: segment.ordinal,
                    position,
                    link: provisional,
                });
                self.pending = capture.map(|capture| PendingFrame {
                    capture,
                    position,
                    payload,
                    span_start,
                    before: self.previous.take(),
                    framing_decided,
                });
                self.previous = Some(KeptItem {
                    prefix,
                    healed: false,
                    past,
                });
                return Ok(());
            }
            self.left_out += segment.frame(
                envelope,
                provisional,
                ItemLocation {
                    position,
                    prefix: &prefix,
                    span_start,
                },
                prepared.map_or(FramePayload::Stored(stored), FramePayload::Checked),
                &mut self.context,
                emit,
            )?;
            if self.observed == self.limits.items {
                self.settle_keys(None, emit)?;
            }
            self.previous = Some(KeptItem {
                prefix,
                healed: false,
                past,
            });
            return Ok(());
        }
        let start = prefix.start();
        if let Some(state) = header {
            self.open_unreadable(
                SegmentOpener::skipped(
                    self.next_ordinal,
                    (start, prefix.end() - start),
                    state,
                    prefix.bytes(),
                ),
                emit,
            );
            self.previous = Some(KeptItem {
                prefix,
                healed: false,
                past,
            });
            return Ok(());
        }
        if let Some(claim) = storage_claim
            && let Some(segment) = &mut self.segment
        {
            segment
                .storage
                .hint(start, prefix.end() - start, claim, |finding| {
                    emit(Event::Storage {
                        segment: segment.ordinal,
                        finding,
                    });
                })?;
            segment.seal = segment.seal.after_storage_item(
                matches!(claim, crate::v2::forward::storage::Claim::Locator(_))
                    && segment.storage.closed_by_locator(),
                prefix.end(),
            );
            if matches!(
                claim,
                crate::v2::forward::storage::Claim::SnapshotLocator(_)
            ) {
                segment.emit_publication(prefix.end(), emit);
            }
            segment.next_position += 1;
            self.previous = Some(KeptItem {
                prefix,
                healed: false,
                past,
            });
            return Ok(());
        }
        let Some(bytes) = prefix.whole() else {
            if start == self.origin {
                return Err(ReadFailure::MissingContent);
            }
            let registry = self
                .segment
                .as_ref()
                .map_or(NonZeroU64::MAX, |segment| segment.registry);
            let kind = Item::classify_prefix(prefix.bytes(), registry);
            if let Some(items) = &mut self.skipped_items {
                *items += 1;
            } else {
                let opaque = match kind {
                    Err(reason) => Err(reason),
                    Ok(ItemKind::Unknown(code)) => Ok(code),
                    _ => return Err(ReadFailure::MissingContent),
                };
                let segment = self.segment.as_mut().ok_or(ReadFailure::MissingContent)?;
                segment.opaque_item(&prefix, span_start, opaque, emit)?;
            }
            self.left_out += 1;
            self.previous = Some(KeptItem {
                prefix,
                healed: false,
                past,
            });
            return Ok(());
        };
        let item = Item::first(bytes)
            .map_err(ReadFailure::Framing)?
            .ok_or(ReadFailure::Empty)?;
        let registry = self
            .segment
            .as_ref()
            .map_or(NonZeroU64::MAX, |segment| segment.registry);
        let classification = item.classify(registry);
        if let Some(items) = &mut self.skipped_items
            && !matches!(classification, Ok(ItemKind::Header | ItemKind::Resync))
        {
            *items += 1;
            self.left_out += 1;
            self.previous = Some(KeptItem {
                prefix,
                healed: false,
                past,
            });
            return Ok(());
        }
        let kind = match classification {
            Ok(kind) => kind,
            Err(reason) => {
                let segment = self
                    .segment
                    .as_mut()
                    .ok_or(ReadFailure::Classification(reason))?;
                segment.opaque_item(&prefix, span_start, Err(reason), emit)?;
                self.left_out += 1;
                self.previous = Some(KeptItem {
                    prefix,
                    healed: false,
                    past,
                });
                return Ok(());
            }
        };
        let opener = match kind {
            ItemKind::Header => Header::decode(item),
            ItemKind::Resync => Header::decode_resync(item),
            _ => {
                if let Some(segment) = self.segment.as_mut() {
                    if let ItemKind::Unknown(code) = kind {
                        segment.opaque_item(&prefix, span_start, Ok(code), emit)?;
                        self.left_out += 1;
                    } else {
                        segment.storage.item(start, item, kind, |finding| {
                            emit(Event::Storage {
                                segment: segment.ordinal,
                                finding,
                            });
                        })?;
                        segment.seal = segment.seal.after_storage_item(
                            kind == ItemKind::Locator && segment.storage.closed_by_locator(),
                            prefix.end(),
                        );
                        if kind == ItemKind::SnapshotLocator {
                            segment.emit_publication(prefix.end(), emit);
                        }
                        segment.next_position += 1;
                    }
                }
                self.previous = Some(KeptItem {
                    prefix,
                    healed: false,
                    past,
                });
                return Ok(());
            }
        };
        match opener {
            Ok(opener) => {
                let resync = Resynchronization::read(
                    opener,
                    start,
                    ResyncReach::Walked,
                    (&past, self.origin == 0),
                    self.limits.payload.decoded_bytes_per_read,
                );
                let observation = SegmentOpener::read(
                    self.next_ordinal,
                    (start, prefix.end() - start),
                    opener,
                    self.previous_link(),
                    resync,
                );
                self.open(opener, bytes, observation, emit)?;
            }
            Err(cause) => self.open_unreadable(
                SegmentOpener::skipped(
                    self.next_ordinal,
                    (start, prefix.end() - start),
                    OpenerState::Unreadable(cause),
                    bytes,
                ),
                emit,
            ),
        }
        self.previous = Some(KeptItem {
            prefix,
            healed: false,
            past,
        });
        Ok(())
    }

    fn settle_pending(
        &mut self,
        decided: Option<LinkCheck>,
        emit: &mut impl FnMut(Event<'_>),
    ) -> Result<(), ReadFailure> {
        if let Some(PendingFrame {
            capture,
            position,
            payload,
            span_start,
            ..
        }) = self.pending.take()
        {
            let segment = self
                .segment
                .as_mut()
                .expect("pending frames belong to readable segments");
            let link = segment
                .chain
                .settle(decided)
                .expect("the stream saved a pending link");
            let frame = capture
                .envelope()
                .expect("pending frames retained their wire fields");
            let previous = self
                .previous
                .as_mut()
                .expect("a held frame is the last complete item");
            self.left_out += segment.frame(
                frame,
                link,
                ItemLocation {
                    position,
                    prefix: &previous.prefix,
                    span_start,
                },
                FramePayload::Checked(payload),
                &mut self.context,
                emit,
            )?;
            previous.healed = link.state == LinkState::Healed;
        }
        Ok(())
    }

    fn previous_link(&self) -> Option<(Digest, Option<u64>)> {
        self.segment
            .as_ref()
            .map(|s| (*s.chain.head(), s.lineage_ordinal))
    }

    fn open(
        &mut self,
        opener: Header<'_>,
        bytes: &[u8],
        observation: SegmentOpener,
        emit: &mut impl FnMut(Event<'_>),
    ) -> Result<(), ReadFailure> {
        let Some(identifier) = opener.identifier() else {
            self.open_unreadable(observation, emit);
            return Ok(());
        };
        let registry = opener.registry_version();
        let stream = opener.profile().is_some_and(is_stream);
        let opener_length = observation.length;
        let mut spans = SpanHistory::new(self.limits.payload.stored_bytes_per_frame, opener_length);
        spans.begin_item(observation.offset);
        spans.advance(bytes)?;
        spans.finish_item(true);
        let ordinal = self.advance_segment(observation.preceding_damage, emit);
        self.skipped_items = None;
        self.skipped_registry = None;
        let segment = Segment {
            seals: Seals::new(
                opener
                    .canonical()
                    .map(|_| (observation.offset, opener_length)),
            ),
            ordinal,
            lineage_ordinal: opener.lineage().map(|lineage| lineage.ordinal.get()),
            registry,
            next_position: 1,
            chain: Chain::new(identifier),
            content: Content::new(ordinal, registry),
            parity: ParityHistory::new(identifier),
            spans,
            opener: identifier,
            authentication: AuthenticationProgress::new(identifier),
            storage: Storage::new(opener_length, stream)?,
            content_stopped: false,
            file_end: FileEnd::NoCommit,
            seal: Seal::Open,
            cadence: stream.then(Cadence::default),
            profile_parity: stream.then(ParityCadence::default),
        };
        self.segment = Some(try_boxed(segment)?);
        emit(Event::Opener(observation));
        Ok(())
    }

    fn open_unreadable(&mut self, opener: SegmentOpener, emit: &mut impl FnMut(Event<'_>)) {
        self.advance_segment(opener.preceding_damage, emit);
        self.earlier = Earlier::Unsealed;
        self.skipped_items = Some(1);
        self.skipped_registry = opener.state.registry();
        emit(Event::Opener(opener));
    }

    fn settle_keys(
        &mut self,
        next: Option<&FrameEnvelope<'_>>,
        emit: &mut impl FnMut(Event<'_>),
    ) -> Result<(), ReadFailure> {
        if let Some(segment) = &mut self.segment {
            self.left_out += segment.seals.before(
                segment.registry,
                next,
                segment.next_position,
                &mut |record, id| {
                    if let Some(id) = id {
                        emit(Event::Identifier(
                            Arrival {
                                segment: record.segment,
                                position: record.position,
                                kind: ArrivalKind::Frame,
                                index: 0,
                                status: ArrivalStatus::Folded,
                                finality: ArrivalFinality::Settled,
                            },
                            id,
                        ));
                    }
                    emit(Event::Fold(record));
                },
            )?;
            segment
                .seals
                .emit_findings(segment.ordinal, |notice| emit(Event::Sealing(notice)));
        }
        Ok(())
    }

    fn advance_segment(
        &mut self,
        preceding_damage: Option<Tail>,
        emit: &mut impl FnMut(Event<'_>),
    ) -> u64 {
        if preceding_damage.is_some() {
            self.earlier = Earlier::Unsealed;
        }
        if let Some(previous) = self.segment.take() {
            if previous.seal.end().is_none() {
                self.earlier = Earlier::Unsealed;
            }
            let progress = previous.progress(preceding_damage);
            emit(Event::SegmentClosed(progress));
            if let Some(finding) = previous
                .cadence
                .and_then(|cadence| cadence.finding(previous.ordinal))
            {
                emit(Event::Profile(finding));
            }
            self.context.visibility.settle(&previous.authentication);
            for finding in previous.storage.findings().into_iter().flatten() {
                emit(Event::Storage {
                    segment: previous.ordinal,
                    finding,
                });
            }
            if let Some(tail) = progress.unprotected_tail {
                emit(Event::UnprotectedTail {
                    segment: previous.ordinal,
                    tail,
                });
            }
            if let Some(tail) = previous.chain.tail() {
                emit(Event::UncommittedTail {
                    segment: previous.ordinal,
                    tail,
                });
            }
        }
        let ordinal = self.next_ordinal;
        self.next_ordinal += 1;
        ordinal
    }
}

impl Segment {
    fn progress(&self, damage: Option<Tail>) -> SegmentProgress {
        segment_progress(
            self.ordinal,
            &self.chain,
            &self.authentication,
            &self.spans,
            damage,
        )
    }

    fn emit_publication(&self, end: u64, emit: &mut impl FnMut(Event<'_>)) {
        if let Some((valid_end, catalog)) = self.storage.snapshot.publication()
            && valid_end == end
        {
            emit(Event::SnapshotPublication {
                segment: self.ordinal,
                end,
                catalog,
            });
        }
    }
    fn opaque_item(
        &mut self,
        prefix: &KeptPrefix,
        span_start: Option<u64>,
        classification: Result<u64, MalformedReason>,
        emit: &mut impl FnMut(Event<'_>),
    ) -> Result<(), ReadFailure> {
        let segment = self.ordinal;
        let position = self.next_position;
        let offset = prefix.start();
        let length = prefix.end() - offset;
        self.storage.frame(offset, length, None, |finding| {
            emit(Event::Storage { segment, finding });
        })?;
        let extent = EndExtent::kept(prefix, span_start);
        if let Some(profile) = &mut self.profile_parity
            && let Some(missing) = profile.advance(position, extent.logical_span(&self.spans))
        {
            self.storage.hold_missing_spans(missing);
        }
        extent.record(&mut self.spans, false)?;
        self.content.mark_doubt();
        if Item::prefix_names_closing_hint(prefix.bytes()) {
            self.seal = self.seal.after_closing_hint(prefix.end());
        } else {
            self.file_end.observe_uncommitted();
            self.seal = Seal::Open;
        }
        self.next_position += 1;
        emit(Event::ItemFinding(ItemFinding {
            segment,
            position,
            offset,
            length,
            classification,
        }));
        match classification {
            Ok(code) => emit(Event::UnknownItem {
                segment,
                position,
                offset,
                code,
            }),
            Err(reason) => emit(Event::Opaque {
                segment,
                position,
                offset,
                reason,
            }),
        }
        Ok(())
    }

    fn end_chain(&self) -> Result<EndChain<'_>, ReadFailure> {
        Ok(EndChain {
            seals: self.seals.snapshot()?,
            chain: self.chain.clone(),
            lineage_ordinal: self.lineage_ordinal,
            registry: self.registry,
            ordinal: self.ordinal,
            next_position: self.next_position,
            opener: self.opener,
            authentication: self.authentication.clone(),
            parity: ParityHistory::new(self.opener),
            preceding_parity: Some(&self.parity),
            content_stopped: self.content_stopped,
            content: self.content.suffix(),
            spans: self.spans.snapshot()?,
            file_end: self.file_end,
            storage: self.storage.snapshot(),
            cadence: self.cadence,
            profile_parity: self.profile_parity,
        })
    }

    fn frame(
        &mut self,
        envelope: FrameEnvelope<'_>,
        link: LinkCheck,
        location: ItemLocation<'_>,
        evidence: FramePayload,
        context: &mut Context<'_>,
        emit: &mut impl FnMut(Event<'_>),
    ) -> Result<u64, ReadFailure> {
        let ItemLocation {
            position,
            prefix,
            span_start,
        } = location;
        let wire = envelope.check_wire_with_link(link, self.registry);
        let payload = match evidence {
            FramePayload::Checked(prepared) => prepared.restore(&envelope)?,
            FramePayload::Stored(stored) => {
                context
                    .decode_errors
                    .checked(envelope.check_decoded_payload(
                        wire.payload,
                        stored,
                        &mut context.payload,
                    ))?
            }
        };
        let checked = envelope.finish_prepared(&wire, payload, &context.payload);
        context
            .visibility
            .observe(checked.frame_type, Some(self.registry));
        let kind = checked.kind;
        let newly_omitted = self
            .seals
            .layout(self.registry, self.ordinal, kind, |notice| {
                emit(Event::Sealing(notice));
            });
        let forbidden = self.seals.forbids(kind);
        debug_assert_eq!(self.next_position, position);
        self.next_position += 1;
        self.storage.frame(
            prefix.start(),
            prefix.end() - prefix.start(),
            kind,
            |finding| {
                emit(Event::Storage {
                    segment: self.ordinal,
                    finding,
                });
            },
        )?;
        let stopped = self.content_stopped;
        self.content_stopped |= matches!(checked.unknown_type, Some(UnknownFrameType::Critical(_)));
        let inner = match &checked.payload.state {
            PayloadState::Verified(bytes)
                if checked.malformed.is_none() && link.state != LinkState::Broken =>
            {
                Some(bytes.as_ref())
            }
            _ => None,
        };
        let index = if let (Some(FrameType::Index), Some(payload)) = (kind, inner)
            && !forbidden
        {
            index::check(
                &envelope,
                payload,
                self.registry,
                self.chain.head(),
                self.chain.range(),
            )
            .map(Some)
        } else {
            Ok(None)
        };
        if !envelope.transparent() {
            let passes = ordinary_item_passes(
                link.state,
                checked.malformed.is_some() || index.is_err(),
                checked.payload.stored,
                matches!(checked.payload.state, PayloadState::Verified(_)),
            );
            let span = EndExtent::kept(prefix, span_start).logical_span(&self.spans);
            if let Some(start) = span_start {
                self.spans.settle_item(start, span.end, passes);
            } else {
                self.spans.begin_item(prefix.start());
                self.spans.advance(original_frame(&envelope, prefix)?)?;
                self.spans.finish_item(passes);
            }
            if let Some(profile) = &mut self.profile_parity {
                if let Some(missing) = profile.advance(position, span) {
                    self.storage.hold_missing_spans(missing);
                }
                self.storage.due_spans(|position, count| {
                    emit(Event::Profile(ProfileViolation::stream(
                        self.ordinal,
                        StreamCheck::ParityMissing,
                        position,
                        count,
                    )));
                });
            }
        }
        let mut parity_unknown = false;
        let mut parity_findings = [None; 4];
        if kind == Some(FrameType::Parity) {
            let check = self.parity.inspect(
                &envelope,
                &checked,
                self.chain.head(),
                self.registry,
                stopped,
            )?;
            let check = self.parity.record(check);
            parity_unknown = matches!(check, ParityCheck::UnknownGeometry { .. });
            if let Some(profile) = &mut self.profile_parity
                && let Some(span) = check.stream_profile_span(&envelope)
            {
                profile.parity(position, span);
            }
            let segment = self.ordinal;
            parity_findings = Self::report_parity(&mut self.spans, check);
            for finding in parity_findings.into_iter().flatten() {
                emit(Event::Parity {
                    segment,
                    position,
                    finding,
                });
            }
        }
        let ordinary = self.chain.range().count().get() - 1;
        let class = link.frame_class(envelope.transparent(), checked.frame_type);
        let commit = self
            .chain
            .retain(link, checked.commit_claim, position, class)
            .map_err(|error| ReadFailure::Segment(crate::v2::SegmentCheckError::Range(error)))?;
        if link.effective_identifier.is_some()
            && let Some(cadence) = &mut self.cadence
            && let Some(finding) = cadence.frame(
                self.ordinal,
                position,
                commit.is_some_and(|commit| commit.valid),
            )
        {
            emit(Event::Profile(finding));
        }
        if self.registry.get() >= crate::v2::snapshot::transport::REGISTRY.get() {
            self.storage.snapshot.frame(
                prefix.start(),
                position,
                &self.opener,
                &envelope,
                crate::v2::snapshot::linked_payload(
                    link,
                    inner,
                    matches!(checked.payload.state, PayloadState::Unchecked(_)),
                    checked.payload.stored,
                    checked.malformed,
                ),
                commit.map(|c| c.valid),
            );
        }
        let segment = self.ordinal;
        let (signature_checks, authenticates) = if let Some(id) = link.effective_identifier {
            let scope = SignatureScope {
                registry: self.registry,
                header: &self.opener,
                identifier: &id,
                ordinary,
                run_start: self.authentication.run_start,
                link_holds: link.state != LinkState::Broken,
                eligible: kind != Some(FrameType::Commit)
                    || commit.is_some_and(|commit| commit.valid),
            };
            let fields = (checked.signatures_valid
                && context
                    .payload
                    .admits_content(envelope.field_length(FrameField::Signatures)))
            .then(|| envelope.read_field(FrameField::Signatures));
            self.authentication
                .record_frame(&context.signatures, fields, scope, kind)?
        } else {
            (Vec::new(), false)
        };
        if !signature_checks.is_empty() {
            emit(Event::Signatures {
                segment,
                position,
                checks: &signature_checks,
            });
        }
        record_frame_end(
            &mut self.file_end,
            envelope.transparent(),
            kind,
            commit,
            authenticates,
        );
        self.seal = self.seal.after_frame(
            commit.is_some_and(|check| check.valid),
            envelope.transparent(),
            kind == Some(FrameType::Index),
            prefix.end(),
        );
        let event = |payload| Event::Frame {
            segment,
            position,
            offset: prefix.start(),
            length: prefix.end() - prefix.start(),
            frame_type: checked.frame_type,
            payload,
            link,
            commit,
            unknown_type: checked.unknown_type,
            stopped,
            stored: checked.payload.stored,
        };
        if kind != Some(FrameType::Sealed) {
            emit(event(PayloadOutcome::from(&checked.payload.state)));
        }
        let settled = |kind, index, status| Arrival {
            kind,
            segment,
            position,
            index,
            status,
            finality: ArrivalFinality::Settled,
        };
        let mut fold = FrameFold::checked(
            &wire,
            checked.malformed.is_some(),
            ParityPayload::from(&checked.payload.state),
            stopped,
            &envelope,
            parity_unknown,
        );
        let prepared_key = if fold == FrameFold::Folded && kind == Some(FrameType::Keys) {
            inner.map(|bytes| {
                self.seals
                    .prepare(position, self.registry, &envelope, bytes, context.sealing)
            })
        } else {
            None
        };
        if !matches!(&prepared_key, Some(Ok(_)))
            && let Some(id) = link.effective_identifier
        {
            emit(Event::Identifier(
                settled(ArrivalKind::Frame, 0, ArrivalStatus::Folded),
                id,
            ));
        }
        if fold != FrameFold::Folded {
            self.content.omit(
                &envelope,
                (
                    checked.kind,
                    checked.link.state,
                    checked.malformed.is_none()
                        && matches!(checked.payload.state, PayloadState::Verified(_)),
                ),
                &context.payload,
                &mut context.values,
                stopped,
            )?;
        }
        let mut skipped_rebuilds = Vec::new();
        let mut findings = FrameFindings {
            wire: checked
                .malformed
                .filter(|_| kind != Some(FrameType::Parity)),
            parity: parity_findings,
            ..FrameFindings::default()
        };
        match index {
            Ok(Some(index)) => {
                findings.index_mismatches = index.mismatches();
                for claim in findings.index_mismatches.into_iter().flatten() {
                    emit(Event::IndexMismatch {
                        segment,
                        position,
                        claim,
                    });
                }
                for (kind, bytes) in index.unverified {
                    let arrival = settled(
                        ArrivalKind::IndexClaim,
                        kind as u64,
                        ArrivalStatus::Unverified,
                    );
                    emit(Event::IndexClaim(arrival, kind, bytes));
                }
            }
            Ok(None) => {}
            Err(error) => {
                let finding =
                    self.reject_content(&envelope, position, ReadFailure::Content(error), emit)?;
                findings.content = Some(finding);
                if !stopped || finding.reason() == OpaqueReason::Malformed {
                    fold = FrameFold::Opaque(finding.reason());
                }
            }
        }
        if forbidden {
            findings.mark_sealing_wire(crate::v2::sealing::FORBIDDEN_INDEX);
            fold = FrameFold::Opaque(OpaqueReason::Malformed);
        }
        let mut pending_key = None;
        let mut verdict = PayloadVerdict::read(&checked.payload.state);
        self.seals.note_envelope(
            &envelope,
            self.registry,
            link.effective_identifier.map(|_| ordinary),
        )?;
        if fold == FrameFold::Folded
            && let (Some(kind), Some(bytes)) = (kind, inner)
        {
            let mut observe = |input: Input<'_>| {
                let checks = self.content.observe(
                    position,
                    input,
                    &mut context.values,
                    &mut context.formed,
                    |arrival, value| emit(Event::Arrival(arrival, value)),
                )?;
                let units = checks.unit_count;
                Ok((checks, units))
            };
            let mut suppression = kind == FrameType::Suppress;
            let result = match kind {
                FrameType::Keys => prepared_key.ok_or(ReadFailure::MissingContent)?.map(|key| {
                    pending_key = Some(key);
                    None
                }),
                FrameType::Sealed => self
                    .seals
                    .open(
                        &envelope,
                        bytes,
                        &mut sealing::Scope {
                            inputs: context.sealing,
                            failures: &mut context.failures,
                            budget: &mut context.payload,
                            registry: self.registry,
                            opener: &self.opener,
                            ordinal: ordinary,
                        },
                        observe,
                    )
                    .map(|(inner, checks)| {
                        suppression = inner == InnerKind::Suppress;
                        context.visibility.folded_seal(suppression);
                        checks
                    }),
                _ => observe(Input {
                    kind,
                    content: envelope.read_field(FrameField::Content),
                    bytes,
                })
                .map(|(checks, _)| Some(checks)),
            };
            match result {
                Ok(checks) => {
                    if suppression {
                        self.authentication.count_folded_suppression(authenticates);
                    }
                    if let Some(mut checks) = checks {
                        skipped_rebuilds = findings.retain_content(&mut checks);
                        emit(Event::Content {
                            segment,
                            position,
                            checks,
                        });
                    }
                }
                Err(error) if matches!(kind, FrameType::Sealed | FrameType::Keys) => {
                    fold = sealing::refusal(error, &mut findings, &mut verdict)?;
                    self.content_stopped |=
                        fold == FrameFold::Opaque(OpaqueReason::UnsupportedCritical);
                }
                Err(error) => {
                    let finding = self.reject_content(&envelope, position, error, emit)?;
                    findings.content = Some(finding);
                    fold = FrameFold::Opaque(finding.reason());
                }
            }
        }
        if kind == Some(FrameType::Sealed) {
            emit(event(verdict.outcome()));
        }
        let result = FrameFoldResult {
            class,
            authenticated: self.authentication.authenticated_frames(),
            segment,
            position,
            offset: prefix.start(),
            length: prefix.end() - prefix.start(),
            frame_type: checked.frame_type,
            state: fold,
            checks: FrameChecks {
                link: link.state,
                stored: checked.payload.stored,
                payload: verdict,
                commit,
                unknown_type: checked.unknown_type,
            },
            findings,
            signatures: signature_checks,
            skipped_rebuilds,
        };
        if let Some(key) = pending_key {
            self.seals.wait(key, result, link.effective_identifier);
        } else {
            emit(Event::Fold(result));
        }
        self.seals
            .emit_findings(self.ordinal, |notice| emit(Event::Sealing(notice)));
        self.seals.index_fold(kind, fold);
        Ok(newly_omitted + fold.left_out())
    }

    fn reject_content(
        &mut self,
        frame: &FrameEnvelope<'_>,
        position: u64,
        failure: ReadFailure,
        emit: &mut impl FnMut(Event<'_>),
    ) -> Result<ContentFinding, ReadFailure> {
        let segment = self.ordinal;
        let critical = frame.read_field(FrameField::Critical).boolean()?;
        let finding = ContentFinding::read(failure, critical)?;
        match finding {
            ContentFinding::Malformed(cause) => emit(Event::MalformedContent {
                segment,
                position,
                cause,
            }),
            ContentFinding::Unknown { kind, offset } => {
                self.content_stopped |= matches!(kind, UnknownFrameType::Critical(_));
                emit(Event::UnknownContent {
                    segment,
                    position,
                    kind,
                    offset,
                });
            }
            ContentFinding::FormedCapacity(requested_total) => emit(Event::FormedCapacity {
                segment,
                position,
                requested_total,
            }),
        }
        Ok(finding)
    }

    fn report_parity(
        spans: &mut SpanHistory<'_>,
        check: ParityCheck<'_>,
    ) -> [Option<ParityFindingKind>; 4] {
        use ParityFindingKind as Kind;
        let mut findings = [None; 4];
        let mut slots = findings.iter_mut();
        let mut report = |finding| {
            *slots
                .next()
                .expect("a parity check reports at most four findings") = Some(finding);
        };
        if !matches!(check, ParityCheck::UnknownGeometry { .. }) {
            spans.judged_parity();
        }
        match check {
            ParityCheck::Damaged => report(Kind::Damaged),
            ParityCheck::Unchecked(refusal) => report(Kind::Unchecked(refusal)),
            ParityCheck::UnknownGeometry { code, report: true } => {
                report(Kind::UnknownGeometry(code));
            }
            ParityCheck::UnknownGeometry { .. } => {}
            ParityCheck::Table {
                table,
                payload_damaged,
            } => {
                if payload_damaged {
                    report(Kind::Damaged);
                }
                if !spans.placement(&table) {
                    report(Kind::Stale);
                    return findings;
                }
                let Some((mismatches, unexplained)) = spans.check(&table) else {
                    return findings;
                };
                let data = mismatches.data_shards().count();
                let parity = mismatches.parity_shards().count();
                if data != 0 {
                    report(Kind::DataMismatch(data));
                }
                if parity != 0 {
                    report(Kind::ParityMismatch(parity));
                }
                if unexplained != 0 {
                    if unexplained == data {
                        report(Kind::Stale);
                        return findings;
                    }
                    report(Kind::Unexplained(unexplained));
                }
                spans.use_span(table.span().end);
            }
        }
        findings
    }
}

#[cfg(test)]
mod tests;
