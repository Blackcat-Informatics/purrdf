// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The complete P9 conversion transaction.

use core::fmt;
use std::{collections::TryReserveError, error::Error, io, ops::Range};

use purrdf_core::StopSignal;
use purrdf_core::canonical_labelling::{LabellingCapacity, Limit, Refusal, ViewError};
use purrdf_hash::blake3;
use purrdf_lex::cbor::{self, StructuralItem, head};

use crate::{
    FastMap,
    reader::{Codec, PayloadCause, PayloadError, payload::FixedTransformAdmission},
    v2::{
        self, CANONICAL_LEVEL, ContentError, ConversionRead, DetectionCapacity, FrameCompression,
        ReadFailure, ReadGraph, ReadLabellingLimits, ReadLimits, SegmentWriteError,
    },
};

use super::{
    ConversionItem, ConversionItems, ConversionPayload,
    blobs::Inline,
    catalog, decode_payload,
    fields::FrameKind,
    file::{self, FrameInput, FramePayload, SourceFile},
    layout::Layout,
    rdf_fold::SourceRdf,
    segments::MapFailure,
    terms::{Failure, Finding},
    visibility,
};

const SOURCE_BYTES_CONTEXT: &str = "gts2 source bytes";
const SELF_DESCRIBE_TAG: u64 = 55_799;

/// Capacities used by both sides of one conversion transaction.
#[derive(Clone, Copy, Debug)]
pub struct ConversionCapacity {
    /// P7 payload, formed, rebuilt and item capacities.
    pub read: v2::ReadCapacity,
    /// Maximum lines admitted to each labelled fold.
    pub labelled_lines: u64,
    /// Maximum aggregate labelled weight.
    pub labelled_bytes_per_read: u64,
    /// One credit for labelling the mapped source, compacting it and
    /// reading the resulting file. An uncovered debit ends the conversion
    /// with [`ConversionError::ReadStopped`] at stage 7 or 8.
    /// With `None`, [`convert`] starts with `u64::MAX`.
    /// [`verify_conversion_proof`] uses this field for its independent
    /// result read and defaults to the ordinary whole-read credit.
    pub labelling_units: Option<u64>,
}

impl Default for ConversionCapacity {
    fn default() -> Self {
        let labelling = ReadLabellingLimits::default();
        Self {
            read: v2::ReadCapacity::default(),
            labelled_lines: labelling.lines_per_fold,
            labelled_bytes_per_read: labelling.bytes_per_read,
            labelling_units: None,
        }
    }
}

/// Whose bytes the result read of a conversion reads, which decides the
/// labelling credit it takes when the capacity names none.
#[derive(Clone, Copy)]
enum ResultBytes {
    /// The result the conversion has just written.
    Produced,
    /// Result bytes supplied to the verifier, which it did not produce.
    Supplied,
}

impl ResultBytes {
    /// The labelling credit of the result read under `capacity`.
    fn labelling_credit(self, capacity: ConversionCapacity) -> u64 {
        capacity.labelling_units.unwrap_or_else(|| match self {
            Self::Produced => u64::MAX,
            Self::Supplied => v2::ReadWork::default().labelling_units,
        })
    }
}

/// A reason from the P9 conversion-reason registry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConversionReason {
    /// The source violates its own generation's structural rules.
    SourceDamaged,
    /// A source payload cannot be decoded by the baseline converter.
    SourceNotDecodable,
    /// A source term, use or visibility relation has no v2 image.
    UnrepresentableTerm,
    /// A source frame or field has no v2 image.
    UnrepresentableFrame,
    /// The two required source reads differ.
    SourceNotDeterministic,
    /// A source, fold or result read exceeds the supplied capacity.
    SourceExceedsCapacity,
    /// Construction and verified result content do not agree.
    ContentMismatch,
}

/// The sole semantic failure published by conversion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConversionStop {
    /// Stable conversion reason.
    pub reason: ConversionReason,
    /// Source item offset, or zero for a file-wide stop.
    pub offset: u64,
}

/// Evidence that binds a canonical result to its first-generation source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConversionProof {
    /// Context-derived digest of all source bytes.
    pub source_bytes: [u8; 32],
    /// Content digest shared by the mapped fold and canonical result.
    pub content: [u8; 32],
    /// Number of source segments.
    pub source_segments: u64,
    /// Number of source frames that hold a signature field.
    pub source_signatures: u64,
}

/// The four independent checks available to a holder of both files and a
/// conversion proof.
///
/// These fields correspond, in order, to P9 section 7.2. Call
/// [`Self::holds`] when a single fail-closed decision is sufficient.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConversionProofChecks {
    /// The context-derived digest of the exact source bytes agrees.
    pub source_bytes: ConversionProofCheck,
    /// The source reader's segment and signature-field counts agree.
    pub source_structure: ConversionProofCheck,
    /// The supplied result is an admitted canonical result with the proved content.
    pub result_content: ConversionProofCheck,
    /// The mapped source fold has the proved content and preserves source visibility.
    pub mapped_content: ConversionProofCheck,
}

/// The outcome of one independent proof-holder check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConversionProofCheck {
    /// The supplied evidence agrees with the independently computed value.
    Holds,
    /// The supplied evidence does not agree or the input is not admissible.
    Fails,
}

impl ConversionProofCheck {
    /// Whether this individual check holds.
    #[must_use]
    pub const fn holds(self) -> bool {
        matches!(self, Self::Holds)
    }
}

impl From<bool> for ConversionProofCheck {
    fn from(holds: bool) -> Self {
        if holds { Self::Holds } else { Self::Fails }
    }
}

impl ConversionProofChecks {
    /// Whether all four proof-holder checks hold.
    #[must_use]
    pub const fn holds(self) -> bool {
        self.source_bytes.holds()
            && self.source_structure.holds()
            && self.result_content.holds()
            && self.mapped_content.holds()
    }
}

/// The canonical bytes and the proof published atomically after verification.
#[derive(Debug, PartialEq, Eq)]
pub struct ConversionOutcome {
    /// Verified canonical v2 bytes.
    pub result: Vec<u8>,
    /// Evidence published beside the result.
    pub proof: ConversionProof,
}

/// A semantic stop or a physical failure that prevented the transaction.
#[derive(Debug)]
pub enum ConversionError {
    /// Normative P9 semantic stop.
    Stopped(ConversionStop),
    /// The operation ended at a failed work debit or a cancellation boundary.
    /// The diagnostic identifies the stage when available.
    ReadStopped(v2::ReadStop),
    /// Allocation, storage or implementation failure outside the semantic result.
    Physical(Box<dyn thin_rust_error::NativeError>),
    /// Native storage refusal, retained inline without allocating an error owner.
    Allocation(TryReserveError),
}

impl fmt::Display for ConversionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stopped(stop) => write!(
                f,
                "conversion stopped at byte {} ({:?})",
                stop.offset, stop.reason
            ),
            Self::ReadStopped(stop) => stop.fmt(f),
            Self::Physical(cause) => cause.fmt(f),
            Self::Allocation(cause) => cause.fmt(f),
        }
    }
}

impl Error for ConversionError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Stopped(_) | Self::ReadStopped(_) => None,
            Self::Physical(cause) => Some(&**cause),
            Self::Allocation(cause) => Some(cause),
        }
    }
}

thin_rust_error::variant_from!(ConversionError { Stopped(ConversionStop), Allocation(TryReserveError) });

impl From<SegmentWriteError> for ConversionError {
    fn from(error: SegmentWriteError) -> Self {
        map_write_error(error)
    }
}

struct CompleteItem<'a> {
    extent: Range<u64>,
    fields: StructuralItem<'a>,
    header: bool,
    has_signature: bool,
}

enum SourceItem<'a> {
    Complete(CompleteItem<'a>),
    Unframed(Range<u64>, cbor::DecodeError),
}

impl SourceItem<'_> {
    fn resource_failure(&self) -> Option<&cbor::DecodeError> {
        match self {
            Self::Unframed(_, cause) if cause.source().is_some() => Some(cause),
            _ => None,
        }
    }

    fn extent(&self) -> &Range<u64> {
        match self {
            Self::Complete(item) => &item.extent,
            Self::Unframed(extent, _) => extent,
        }
    }
}

/// Convert one complete first-generation file to a verified canonical v2 file.
///
/// No result or proof is returned until the canonical result has been read and
/// compared with the constructed fold.
///
/// # Errors
/// Returns the first conversion stop, labelling budget refusal or native failure.
pub fn convert(
    source: &[u8],
    capacity: ConversionCapacity,
) -> Result<ConversionOutcome, ConversionError> {
    convert_with_stop(source, capacity, None)
}

/// Convert a first-generation file under a caller's cancellation signal.
/// The signal must remain set after cancellation. It takes precedence
/// over an insufficient credit at the same observation point.
///
/// # Errors
/// Returns the errors of [`convert`] or [`ConversionError::ReadStopped`]
/// on cancellation. A stop publishes neither bytes nor a proof.
pub fn convert_with_stop(
    source: &[u8],
    capacity: ConversionCapacity,
    signal: Option<&dyn StopSignal>,
) -> Result<ConversionOutcome, ConversionError> {
    use v2::{ReadStop, StageTag};
    let check = |stage| v2::observe_work(signal, stage).map_err(ConversionError::ReadStopped);
    check(None)?;
    // Each cursor frames the same immutable source independently. Compare its
    // exact item boundaries as they arrive; neither read retains a file-sized
    // item table. A tentative stop is private until both reads reach the end.
    let first_digest = blake3::derive_key(SOURCE_BYTES_CONTEXT, source);
    let mut first_failure = None;
    let mut first = source_items(source).inspect(|item| {
        if let Some(error) = item.resource_failure() {
            first_failure = Some(error.clone());
        }
    });
    let mut second_failure = None;
    let mut extents_agree = true;
    let mut second = source_items(source).inspect(|item| {
        if let Some(error) = item.resource_failure() {
            second_failure = Some(error.clone());
        }
        extents_agree &= first
            .next()
            .is_some_and(|other| other.extent() == item.extent());
    });
    let admission = fold_source(&mut second, source, capacity);
    second.for_each(drop);
    let first_remaining = first.count();
    if let Some(error) = first_failure.or(second_failure) {
        return Err(physical(error));
    }
    let source_digest = blake3::derive_key(SOURCE_BYTES_CONTEXT, source);
    if first_digest != source_digest || first_remaining != 0 || !extents_agree {
        return Err(stop(ConversionReason::SourceNotDeterministic, 0));
    }

    let (mapped, source_segments, source_signatures) = admission?;
    let mut credit = ResultBytes::Produced.labelling_credit(capacity);
    let (result, source_content) = mapped.canonical(|constructed| {
        // Weight limits apply to each read. Only the L1 credit carries
        // across the mapped fold, compaction and the final read.
        let mut label = |stage| {
            check(Some(stage))?;
            let mut limits =
                LabellingCapacity::new(capacity.labelled_lines, capacity.labelled_bytes_per_read)
                    .with_credit(credit, signal);
            let labels = constructed
                .label(Limit::new(u64::MAX), &mut limits)
                .map_err(|error| match error {
                    SegmentWriteError::Labelling(ViewError::Exhausted) => {
                        ConversionError::ReadStopped(ReadStop::budget(stage))
                    }
                    SegmentWriteError::Labelling(ViewError::Stopped) => {
                        ConversionError::ReadStopped(ReadStop::cancelled(Some(stage)))
                    }
                    error => map_write_error(error),
                })?;
            credit = limits
                .remaining_credit()
                .expect("both conversion runs install credit");
            Ok::<_, ConversionError>(labels)
        };
        let source_labels = label(StageTag::ConverterLabelling)?;
        let Some(source_content) = source_labels.content_digest else {
            return Err(stop(ConversionReason::ContentMismatch, 0));
        };

        drop(source_labels);
        let compact_labels = label(StageTag::ConverterCompaction)?;
        let compression = FrameCompression::level(CANONICAL_LEVEL)
            .map_err(|error| map_write_error(SegmentWriteError::Io(io::Error::other(error))))?;
        let result = constructed
            .write(compact_labels, compression, Vec::new())
            .map_err(map_write_error)?;
        Ok((result, source_content))
    })?;

    let result_content = read_result(
        &result,
        ConversionCapacity {
            labelling_units: Some(credit),
            ..capacity
        },
        ResultBytes::Produced,
        signal,
    )?;
    if result_content != source_content {
        return Err(stop(ConversionReason::ContentMismatch, 0));
    }
    check(None)?;
    if let Some(offset) = visibility::mismatch_offset(&mapped)? {
        return Err(stop(ConversionReason::UnrepresentableTerm, offset));
    }
    Ok(ConversionOutcome {
        result,
        proof: ConversionProof {
            source_bytes: source_digest,
            content: source_content,
            source_segments,
            source_signatures,
        },
    })
}

/// Check a conversion proof against the exact source and result bytes.
///
/// This is the holder-side P9 section 7.2 procedure. It reads the supplied
/// result and independently maps the supplied source; it does not call
/// [`convert`] or compare the result with bytes emitted by a new conversion.
/// A source mapping stop fails the mapped-content check. The segment and
/// signature counts are judged independently over complete source items.
pub fn verify_conversion_proof(
    source: &[u8],
    result: &[u8],
    proof: ConversionProof,
    capacity: ConversionCapacity,
) -> Result<ConversionProofChecks, ConversionError> {
    let source_bytes = blake3::derive_key(SOURCE_BYTES_CONTEXT, source) == proof.source_bytes;
    let result_content = proof_digest_holds(
        read_result(result, capacity, ResultBytes::Supplied, None),
        proof.content,
    )?;
    let (source_structure, mapped_content) =
        match fold_source(source_items(source), source, capacity) {
            Ok((mapped, segments, signatures)) => (
                segments == proof.source_segments && signatures == proof.source_signatures,
                proof_digest_holds(mapped_content_digest(&mapped, capacity), proof.content)?
                    && visibility::mismatch_offset(&mapped)?.is_none(),
            ),
            Err(ConversionError::Stopped(_)) => {
                (source_counts_match(source, proof, capacity)?, false)
            }
            Err(error) => return Err(error),
        };

    Ok(ConversionProofChecks {
        source_bytes: ConversionProofCheck::from(source_bytes),
        source_structure: ConversionProofCheck::from(source_structure),
        result_content: ConversionProofCheck::from(result_content),
        mapped_content: ConversionProofCheck::from(mapped_content),
    })
}

fn proof_digest_holds(
    observed: Result<[u8; 32], ConversionError>,
    expected: [u8; 32],
) -> Result<bool, ConversionError> {
    match observed {
        Ok(digest) => Ok(digest == expected),
        Err(ConversionError::Stopped(_)) => Ok(false),
        Err(error) => Err(error),
    }
}

/// A mapping refusal can precede more complete frames, including signed ones.
/// Count their envelopes without interpreting the refused content.
fn source_counts_match(
    source: &[u8],
    proof: ConversionProof,
    capacity: ConversionCapacity,
) -> Result<bool, ConversionError> {
    let mut segments = 0;
    let mut signatures = 0;
    for (ordinal, item) in source_items(source).enumerate() {
        if let Some(cause) = item.resource_failure() {
            return Err(physical(cause.clone()));
        }
        let SourceItem::Complete(item) = item else {
            return Ok(false);
        };
        if ordinal as u64 >= capacity.read.items
            || item.extent.end - item.extent.start > capacity.read.payload.stored_bytes_per_frame
        {
            return Ok(false);
        }
        if item.header {
            match validate_header(source, &item) {
                Ok(()) => segments += 1,
                Err(ConversionError::Stopped(_)) => return Ok(false),
                Err(error) => return Err(error),
            }
        } else if segments == 0 {
            return Ok(false);
        } else {
            signatures += u64::from(item.has_signature);
        }
    }
    Ok(segments > 0 && (segments, signatures) == (proof.source_segments, proof.source_signatures))
}

fn mapped_content_digest(
    mapped: &file::MappedFile<'_>,
    capacity: ConversionCapacity,
) -> Result<[u8; 32], ConversionError> {
    mapped.canonical(|constructed| {
        let mut source_capacity =
            LabellingCapacity::new(capacity.labelled_lines, capacity.labelled_bytes_per_read);
        constructed
            .label(Limit::new(u64::MAX), &mut source_capacity)
            .map_err(map_write_error)?
            .content_digest
            .ok_or_else(|| stop(ConversionReason::ContentMismatch, 0))
    })
}

fn source_items(source: &[u8]) -> impl Iterator<Item = SourceItem<'_>> {
    let mut cursor = ConversionItems::new(source);
    std::iter::from_fn(move || cursor.next()).map(|item| match item {
        ConversionItem::Complete {
            extent,
            fields,
            header,
            has_signature,
        } => SourceItem::Complete(CompleteItem {
            extent,
            fields,
            header,
            has_signature,
        }),
        ConversionItem::Unframed { extent, failure } => SourceItem::Unframed(extent, failure.cause),
    })
}

fn fold_source<'a>(
    read: impl Iterator<Item = SourceItem<'a>>,
    source: &'a [u8],
    capacity: ConversionCapacity,
) -> Result<(file::MappedFile<'a>, u64, u64), ConversionError> {
    let mut items = read.enumerate().peekable();
    if items.peek().is_none() {
        return Err(stop(ConversionReason::SourceDamaged, 0));
    }
    let mut fold = SourceFold::default();
    while let Some((ordinal, item)) = items.next() {
        let extent = match &item {
            SourceItem::Complete(item) => {
                if item.header {
                    fold.check_stop(true)?;
                }
                &item.extent
            }
            SourceItem::Unframed(extent, cause) => {
                if cause.source().is_some() {
                    return Err(physical(cause.clone()));
                }
                extent
            }
        };
        let stored = extent.end.saturating_sub(extent.start);
        if ordinal as u64 >= capacity.read.items
            || stored > capacity.read.payload.stored_bytes_per_frame
        {
            return Err(fold.capacity_stop(extent.start, matches!(item, SourceItem::Unframed(..))));
        }
        let SourceItem::Complete(item) = item else {
            fold.retain(ConversionStop {
                reason: ConversionReason::SourceDamaged,
                offset: extent.start,
            });
            // The framer found an incomplete suffix, not an intact but
            // withheld item that could complete the segment's claim.
            break;
        };
        let kind = if item.header {
            None
        } else {
            Some(frame_kind(field(item.fields, "t", item.extent.start)?))
        };
        let result = if let Some(kind) = kind {
            fold.frame(&item, kind, capacity)
        } else {
            fold.header(source, &item)
        };
        match result {
            Ok(()) => {}
            Err(ConversionError::Stopped(item_stop))
                if item_stop.reason == ConversionReason::SourceExceedsCapacity =>
            {
                // At a known segment end, only an index envelope could still
                // supply a footer. An invalid kind cannot be that index.
                let segment_end = items.peek().is_none_or(|(_, next)| match next {
                    SourceItem::Complete(next) => next.header,
                    SourceItem::Unframed(..) => true,
                });
                let complete_layout =
                    segment_end && kind.is_some_and(|kind| kind != Ok(FrameKind::Index));
                return Err(fold.capacity_stop(item_stop.offset, complete_layout));
            }
            Err(ConversionError::Stopped(item_stop)) => fold.retain(item_stop),
            Err(error) => return Err(error),
        }
        if let Some(stop) = fold.layout_stop(false) {
            return Err(stop.into());
        }
        if fold.layout.is_none() {
            fold.check_stop(false)?;
        }
    }
    fold.check_stop(true)?;
    let mapped = fold.file.map().map_err(map_file_error)?;
    Ok((mapped, fold.segments, fold.signatures))
}

#[derive(Default)]
struct SourceFold<'a> {
    file: SourceFile<'a>,
    catalog: FastMap<i128, Codec>,
    previous: Option<[u8; 32]>,
    ids: Vec<Option<[u8; 32]>>,
    roots: crate::mmr::PrefixRoots,
    opener_offset: u64,
    layout: Option<Layout>,
    rejected_header_rdf: Option<SourceRdf>,
    first_stop: Option<ConversionStop>,
    decoded_total: u64,
    segments: u64,
    signatures: u64,
}

impl<'a> SourceFold<'a> {
    fn retain(&mut self, stop: ConversionStop) {
        if self.first_stop.is_none() {
            self.first_stop = Some(stop);
        }
    }

    fn layout_stop(&self, complete: bool) -> Option<ConversionStop> {
        self.layout
            .as_ref()
            .filter(|layout| layout.broken(complete))
            .map(|_| ConversionStop {
                reason: ConversionReason::SourceDamaged,
                offset: self.opener_offset,
            })
    }

    fn check_stop(&self, complete: bool) -> Result<(), ConversionError> {
        match self.layout_stop(complete).or(self.first_stop) {
            Some(stop) => Err(stop.into()),
            None => Ok(()),
        }
    }

    fn capacity_stop(&self, offset: u64, complete_layout: bool) -> ConversionError {
        self.layout_stop(complete_layout)
            .or(self.first_stop)
            .map_or_else(
                || stop(ConversionReason::SourceExceedsCapacity, offset),
                Into::into,
            )
    }

    fn header(&mut self, source: &[u8], item: &CompleteItem<'_>) -> Result<(), ConversionError> {
        self.layout = None;
        self.rejected_header_rdf = None;
        let offset = item.extent.start;
        validate_header(source, item)?;
        let id = identity(
            item.fields,
            &["id"],
            field(item.fields, "id", offset)?,
            offset,
        )?;
        self.catalog = catalog(item.fields).map_err(|error| map_source_error(error, offset))?;
        self.previous = Some(id);
        self.opener_offset = offset;
        self.ids.clear();
        self.roots.clear();
        self.segments = increment(self.segments, "source segment count exceeds u64")?;
        if text_equals(field(item.fields, "layout", offset)?, "streamable") {
            self.layout = Some(Layout::default());
        }
        if let Err(error) = self.file.header(offset, item.fields) {
            if self.layout.is_some() {
                self.rejected_header_rdf = Some(SourceRdf::new(offset));
            }
            return Err(map_source_error(error, offset));
        }
        Ok(())
    }

    fn frame(
        &mut self,
        item: &CompleteItem<'a>,
        kind: Result<FrameKind, ConversionReason>,
        capacity: ConversionCapacity,
    ) -> Result<(), ConversionError> {
        let offset = item.extent.start;
        if self.segments == 0 {
            return Err(stop(ConversionReason::SourceDamaged, offset));
        }
        if item.fields.major() != head::MAP {
            self.ids.try_reserve(1)?;
            self.ids.push(None);
            self.previous = None;
            return Err(stop(ConversionReason::SourceDamaged, offset));
        }
        let payload = self.decode(item.fields, kind, offset, capacity)?;
        self.ids.try_reserve(1)?;
        // A payload refusal that is not capacity loses to envelope and link
        // damage. Preserve the physical slots for a later footer's count.
        let stored_id = field(item.fields, "id", offset)?;
        let id_result = identity(item.fields, &["id", "sig"], stored_id, offset);
        let id = id_result
            .as_ref()
            .ok()
            .copied()
            .or_else(|| digest_field(stored_id));
        let expected_previous = core::mem::replace(&mut self.previous, id);
        self.ids.push(id);
        let id = id_result?;
        let actual_previous = digest_field(field(item.fields, "prev", offset)?);
        let damaged = matches!(kind, Err(ConversionReason::SourceDamaged))
            || expected_previous.is_none()
            || actual_previous != expected_previous;
        let frame_stop = damaged.then(|| stop(ConversionReason::SourceDamaged, offset));
        if damaged && self.layout.is_none() {
            return Err(stop(ConversionReason::SourceDamaged, offset));
        }
        let payload = payload.ok_or_else(|| {
            stop(
                if damaged {
                    ConversionReason::SourceDamaged
                } else {
                    ConversionReason::SourceNotDecodable
                },
                offset,
            )
        })?;
        let kind = kind.map_err(|reason| {
            stop(
                if damaged {
                    ConversionReason::SourceDamaged
                } else {
                    reason
                },
                offset,
            )
        })?;
        let frame = FrameInput {
            id,
            offset,
            position: self.ids.len() as u64,
            kind,
            fields: item.fields,
        };
        let inspected = self.inspect_frame(&frame, payload, frame_stop.is_none());
        if let Err(error @ (ConversionError::Physical(_) | ConversionError::Allocation(_))) =
            inspected
        {
            return Err(error);
        }
        if let Some(frame_stop) = frame_stop {
            return Err(frame_stop);
        }
        inspected?;
        if item.has_signature {
            self.signatures = increment(self.signatures, "source signature count exceeds u64")?;
        }
        Ok(())
    }

    fn inspect_frame(
        &mut self,
        frame: &FrameInput<'_>,
        payload: ConversionPayload<'a>,
        intact_link: bool,
    ) -> Result<(), ConversionError> {
        let offset = frame.offset;
        let (structure, inline) = match payload {
            ConversionPayload::Inline(item) => (item, None),
            ConversionPayload::Transformed(ref bytes) => (
                Some(
                    StructuralItem::parse(bytes, super::SOURCE_LIMITS).map_err(|error| {
                        if frame.kind == FrameKind::Index && error.source().is_none() {
                            stop(ConversionReason::SourceNotDecodable, offset)
                        } else {
                            classify_decode(&error, offset)
                        }
                    })?,
                ),
                None,
            ),
            ConversionPayload::Blob(bytes) => (None, Some(Inline::new(bytes))),
        };
        let payload = FramePayload { structure, inline };
        if frame.kind == FrameKind::Index {
            let preceding = &self.ids[..self.ids.len() - 1];
            let index = Index::read(structure, offset)?;
            if let Some(layout) = &mut self.layout {
                index.observe_layout(layout, frame.position, preceding);
            }
            if self.first_stop.is_none() && intact_link {
                index.validate(preceding, &mut self.roots, offset)?;
            }
        }
        if self.first_stop.is_none() && intact_link {
            return self
                .file
                .frame(frame, payload, self.layout.as_mut())
                .map_err(|error| map_source_error(error, offset));
        }
        if let Some(layout) = &mut self.layout {
            let rdf = self
                .rejected_header_rdf
                .as_mut()
                .or_else(|| self.file.evidence_rdf())
                .ok_or_else(|| {
                    physical(io::Error::other("layout inspection lacks a source segment"))
                })?;
            file::observe_layout(rdf, frame, payload, layout)
                .map_err(|error| map_source_error(error, offset))?;
        }
        Ok(())
    }

    fn decode(
        &mut self,
        fields: StructuralItem<'a>,
        kind: Result<FrameKind, ConversionReason>,
        offset: u64,
        capacity: ConversionCapacity,
    ) -> Result<Option<ConversionPayload<'a>>, ConversionError> {
        let chain = field(fields, "x", offset)?;
        if chain.is_some_and(|chain| chain.array().is_none()) {
            return Ok(None);
        }
        let limit =
            usize::try_from(capacity.read.payload.decoded_bytes_per_frame).unwrap_or(usize::MAX);
        let final_limit = usize::try_from(
            capacity
                .read
                .payload
                .decoded_bytes_per_read
                .saturating_sub(self.decoded_total),
        )
        .unwrap_or(usize::MAX);
        let untransformed = chain
            .and_then(StructuralItem::array)
            .is_none_or(|mut chain| chain.next().is_none());
        let mut admission = FixedTransformAdmission::new(if untransformed {
            limit.min(final_limit)
        } else {
            limit
        });
        let decoded = decode_payload(
            fields,
            &self.catalog,
            kind == Ok(FrameKind::Blob),
            &mut admission,
        );
        self.account_decoded(decoded, offset, capacity)
    }

    fn account_decoded(
        &mut self,
        decoded: Result<ConversionPayload<'a>, PayloadError>,
        offset: u64,
        capacity: ConversionCapacity,
    ) -> Result<Option<ConversionPayload<'a>>, ConversionError> {
        let mut charge = |len| {
            let decoded = u64::try_from(len).unwrap_or(u64::MAX);
            self.decoded_total = self.decoded_total.saturating_add(decoded);
            if decoded > capacity.read.payload.decoded_bytes_per_frame
                || self.decoded_total > capacity.read.payload.decoded_bytes_per_read
            {
                return Err(stop(ConversionReason::SourceExceedsCapacity, offset));
            }
            Ok(())
        };
        match decoded {
            Ok(payload) => {
                charge(payload.decoded_len())?;
                Ok(Some(payload))
            }
            Err(PayloadError::Damaged(PayloadCause::Allocation(cause))) => Err(cause.into()),
            Err(error @ (PayloadError::Unavailable { .. } | PayloadError::Damaged(_))) => {
                let resource_failure = match &error {
                    PayloadError::Damaged(PayloadCause::Cbor(cause)) => cause.source().is_some(),
                    PayloadError::Damaged(PayloadCause::DecodedCbor { cause, .. }) => {
                        cause.source().is_some()
                    }
                    PayloadError::Damaged(PayloadCause::Stream(cause)) => {
                        matches!(cause.original().get_ref(), Some(error) if error.is::<TryReserveError>())
                    }
                    _ => false,
                };
                if resource_failure {
                    return Err(physical(error));
                }
                if let Some(decoded) = error.decoded_extent() {
                    charge(decoded)?;
                }
                Ok(None)
            }
            Err(error) => Err(map_payload_error(error, offset)),
        }
    }
}

fn increment(count: u64, message: &'static str) -> Result<u64, ConversionError> {
    count
        .checked_add(1)
        .ok_or_else(|| physical(io::Error::other(message)))
}

fn validate_header(source: &[u8], item: &CompleteItem<'_>) -> Result<(), ConversionError> {
    let start =
        usize::try_from(item.extent.start).map_err(|error| physical(io::Error::other(error)))?;
    let end =
        usize::try_from(item.extent.end).map_err(|error| physical(io::Error::other(error)))?;
    let raw = StructuralItem::parse(&source[start..end], super::SOURCE_LIMITS)
        .map_err(|error| classify_decode(&error, item.extent.start))?;
    if raw.tag().is_some_and(|(tag, _)| tag != SELF_DESCRIBE_TAG)
        || !text_equals(
            field(item.fields, "gts", item.extent.start)?,
            crate::wire::MAGIC,
        )
        || integer(field(item.fields, "v", item.extent.start)?)
            != Some(i128::from(crate::wire::VERSION))
    {
        return Err(stop(ConversionReason::SourceDamaged, item.extent.start));
    }
    Ok(())
}

fn frame_kind(item: Option<StructuralItem<'_>>) -> Result<FrameKind, ConversionReason> {
    let item = item.ok_or(ConversionReason::SourceDamaged)?;
    let chunks = item
        .text_chunks()
        .ok_or(ConversionReason::UnrepresentableFrame)?;
    // Every registered generation 1 frame name fits in the longest spelling.
    let mut name = [0; "snapshot".len()];
    let len = chunks.byte_len();
    let bytes = name
        .get_mut(..len)
        .ok_or(ConversionReason::UnrepresentableFrame)?;
    for (slot, byte) in bytes.iter_mut().zip(chunks.flatten().copied()) {
        *slot = byte;
    }
    std::str::from_utf8(bytes)
        .ok()
        .and_then(FrameKind::from_name)
        .ok_or(ConversionReason::UnrepresentableFrame)
}

fn identity(
    fields: StructuralItem<'_>,
    excluded: &[&str],
    stored: Option<StructuralItem<'_>>,
    offset: u64,
) -> Result<[u8; 32], ConversionError> {
    let damage = || stop(ConversionReason::SourceDamaged, offset);
    let writer_error = |error| match error {
        cbor::WriteError::Decode(cause) if cause.source().is_some() => {
            classify_decode(&cause, offset)
        }
        cbor::WriteError::Io(cause) => physical(cause),
        _ => damage(),
    };
    let Some(stored) = digest_field(stored) else {
        return Err(damage());
    };
    let mut ordinary = blake3::Hasher::new();
    cbor::write_canonical_structural_map(fields, excluded, &mut ordinary).map_err(writer_error)?;
    let ordinary = *ordinary.finalize().as_bytes();
    if stored == ordinary {
        return Ok(ordinary);
    }
    let mut wide = blake3::Hasher::new();
    cbor::write_canonical_structural_map_wide(fields, excluded, &mut wide).map_err(writer_error)?;
    let wide = *wide.finalize().as_bytes();
    (stored == wide).then_some(wide).ok_or_else(damage)
}

struct Index<'a> {
    count: Option<StructuralItem<'a>>,
    head: Option<StructuralItem<'a>>,
    mmr: Option<StructuralItem<'a>>,
}

impl<'a> Index<'a> {
    fn read(payload: Option<StructuralItem<'a>>, offset: u64) -> Result<Self, ConversionError> {
        let payload = payload
            .filter(|item| item.major() == head::MAP)
            .ok_or_else(|| stop(ConversionReason::SourceNotDecodable, offset))?;
        let read = |name| field(payload, name, offset);
        Ok(Self {
            count: read("count")?,
            head: read("head")?,
            mmr: read("mmr")?,
        })
    }

    fn observe_layout(&self, layout: &mut Layout, position: u64, preceding: &[Option<[u8; 32]>]) {
        let Some(count) = integer(self.count).and_then(|count| u64::try_from(count).ok()) else {
            return;
        };
        if self.head.is_none_or(|head| head.major() != head::BYTES) {
            return;
        }
        let actual = count
            .checked_sub(1)
            .and_then(|slot| usize::try_from(slot).ok())
            .and_then(|slot| preceding.get(slot))
            .and_then(Option::as_ref);
        let head = digest_field(self.head);
        layout.footer(
            position,
            count,
            head.as_ref().map_or(&[], <[u8; 32]>::as_slice),
            actual.map(<[u8; 32]>::as_slice),
        );
    }

    fn validate(
        &self,
        preceding: &[Option<[u8; 32]>],
        roots: &mut crate::mmr::PrefixRoots,
        offset: u64,
    ) -> Result<(), ConversionError> {
        let damage = || stop(ConversionReason::SourceDamaged, offset);
        let Some(count) = self.count else {
            return if self.head.is_none() && self.mmr.is_none() {
                Ok(())
            } else {
                Err(damage())
            };
        };
        let count = integer(Some(count))
            .and_then(|count| usize::try_from(count).ok())
            .filter(|&count| count <= preceding.len())
            .ok_or_else(damage)?;
        if count > 0
            && (preceding[count - 1].is_none() || digest_field(self.head) != preceding[count - 1])
        {
            return Err(damage());
        }
        if let Some(mmr) = self.mmr {
            let mmr = digest_field(Some(mmr)).ok_or_else(damage)?;
            if roots.len() < count {
                for id in &preceding[roots.len()..count] {
                    roots.push(id.as_ref().ok_or_else(damage)?)?;
                }
            }
            if roots.root(count) != mmr {
                return Err(damage());
            }
        }
        Ok(())
    }
}

fn read_result(
    result: &[u8],
    capacity: ConversionCapacity,
    bytes: ResultBytes,
    signal: Option<&dyn StopSignal>,
) -> Result<[u8; 32], ConversionError> {
    let stored_limit =
        usize::try_from(capacity.read.payload.stored_bytes_per_frame).unwrap_or(usize::MAX);
    let limits = ReadLimits {
        detection: DetectionCapacity {
            encoded_opener_bytes: stored_limit,
            nesting_depth: usize::MAX,
            work: usize::MAX,
        },
        first_generation: crate::reader::GtsReadLimits::DEFAULT,
        second_generation: capacity.read,
        second_generation_nesting_depth: usize::MAX,
        labelling: Some(ReadLabellingLimits {
            lines_per_fold: capacity.labelled_lines,
            bytes_per_read: capacity.labelled_bytes_per_read,
        }),
        work: v2::ReadWork {
            labelling_units: bytes.labelling_credit(capacity),
            ..v2::ReadWork::default()
        },
    };
    let mut signatures = v2::SignatureInputs::default();
    if let Some(signal) = signal {
        signatures = signatures.with_stop(signal);
    }
    let graph = match v2::read_second_only_with_file_outcome(result, limits, &signatures, None) {
        Ok(v2::WholeFileRead::Opened(file)) => {
            let ReadGraph::Second(graph) = file.graph else {
                return Err(stop(ConversionReason::ContentMismatch, 0));
            };
            graph
        }
        Ok(v2::WholeFileRead::Unopened(file)) => {
            let reason = if matches!(file.finding(), v2::FileFinding::ItemCount(_))
                || matches!(
                    file.recovery_finding(),
                    Some(v2::FileFinding::RecoveryCapacity { .. })
                ) {
                ConversionReason::SourceExceedsCapacity
            } else {
                ConversionReason::ContentMismatch
            };
            return Err(stop(reason, 0));
        }
        Err(v2::ReadError {
            failure: ReadFailure::Stopped(read_stop),
            ..
        }) => {
            // P9-60 assigns all three runs of the conversion's result read
            // to stage 7. A proof holder performs an independent P7 read.
            let stop = if matches!(bytes, ResultBytes::Produced)
                && read_stop
                    .stage
                    .is_some_and(|s| s.resource() == v2::BudgetResource::Labelling)
            {
                let stage = v2::StageTag::ConverterLabelling;
                match read_stop.stopped {
                    v2::ReadStopped::Budget { .. } => v2::ReadStop::budget(stage),
                    v2::ReadStopped::Cancelled => v2::ReadStop::cancelled(Some(stage)),
                }
            } else {
                read_stop
            };
            return Err(ConversionError::ReadStopped(stop));
        }
        Err(error) if result_capacity_failure(&error.failure) => {
            return Err(stop(ConversionReason::SourceExceedsCapacity, 0));
        }
        Err(error) => return Err(physical(error)),
    };
    match graph.conversion_read().map_err(|error| match error {
        v2::ReportError::Allocation(cause) => cause.into(),
        v2::ReportError::Io(cause) => physical(cause),
    })? {
        ConversionRead::Capacity => Err(stop(ConversionReason::SourceExceedsCapacity, 0)),
        ConversionRead::Mismatch => Err(stop(ConversionReason::ContentMismatch, 0)),
        ConversionRead::Verified(digest) => Ok(digest),
    }
}

fn result_capacity_failure(failure: &ReadFailure) -> bool {
    matches!(
        failure,
        ReadFailure::ItemCapacity { .. }
            | ReadFailure::DetectionBytes { .. }
            | ReadFailure::PayloadRefusal(
                v2::PayloadRefusal::StoredSize(_)
                    | v2::PayloadRefusal::DecodedSize(_)
                    | v2::PayloadRefusal::TotalDecoded(_)
                    | v2::PayloadRefusal::NestingDepth
            )
            | ReadFailure::Content(ContentError::FormedCapacity(_))
            | ReadFailure::RebuildCapacity(_)
            | ReadFailure::RecoveryRefused(_)
    )
}

fn map_payload_error(error: PayloadError, offset: u64) -> ConversionError {
    let reason = match error {
        PayloadError::Budget(_) => ConversionReason::SourceExceedsCapacity,
        PayloadError::Unavailable { .. } | PayloadError::Damaged(_) => {
            ConversionReason::SourceNotDecodable
        }
        PayloadError::Cancelled | PayloadError::Dictionary(_) => {
            return physical(error);
        }
    };
    stop(reason, offset)
}

fn map_source_error(error: Failure, offset: u64) -> ConversionError {
    match error {
        Failure::Semantic(finding) => stop(finding_reason(finding), offset),
        Failure::Decode(error) | Failure::Encode(cbor::WriteError::Decode(error)) => {
            classify_decode(&error, offset)
        }
        Failure::Allocation(error) => error.into(),
        Failure::Encode(error) => physical(error),
        Failure::Write(error) => physical(error),
    }
}

fn map_file_error(error: MapFailure) -> ConversionError {
    match error {
        MapFailure::Source(error) => map_source_error(error, 0),
        MapFailure::Value(error) => physical(error),
    }
}

fn finding_reason(finding: Finding) -> ConversionReason {
    match finding {
        Finding::Reference | Finding::BlobDigest => ConversionReason::SourceDamaged,
        Finding::Payload => ConversionReason::SourceNotDecodable,
        Finding::Shape | Finding::Position => ConversionReason::UnrepresentableTerm,
        Finding::RowShape | Finding::FrameShape => ConversionReason::UnrepresentableFrame,
    }
}

fn classify_decode(error: &cbor::DecodeError, offset: u64) -> ConversionError {
    if let Some(cause) = error.allocation_cause() {
        return cause.clone().into();
    }
    if error.source().is_some() {
        return physical(error.clone());
    }
    let reason = if error.kind() == cbor::DecodeErrorKind::InvalidUtf8 {
        ConversionReason::UnrepresentableTerm
    } else {
        ConversionReason::SourceDamaged
    };
    stop(reason, offset)
}

fn map_write_error(error: SegmentWriteError) -> ConversionError {
    match error {
        SegmentWriteError::Labelling(
            ViewError::Lowering(_)
            | ViewError::Refused(Refusal::Width { .. } | Refusal::Limit { .. }),
        ) => stop(ConversionReason::SourceExceedsCapacity, 0),
        SegmentWriteError::IncompleteFold => stop(ConversionReason::ContentMismatch, 0),
        error => physical(error),
    }
}

fn text_equals(item: Option<StructuralItem<'_>>, expected: &str) -> bool {
    item.and_then(StructuralItem::text_chunks)
        .is_some_and(|chunks| chunks.flatten().copied().eq(expected.bytes()))
}

fn field<'a>(
    item: StructuralItem<'a>,
    name: &str,
    offset: u64,
) -> Result<Option<StructuralItem<'a>>, ConversionError> {
    item.get(name)
        .map_err(|error| classify_decode(&error, offset))
}

fn integer(item: Option<StructuralItem<'_>>) -> Option<i128> {
    let item = item.filter(|v| v.major() <= head::NEGATIVE)?;
    item.decode().ok()?.as_integer().map(i128::from)
}

fn digest_field(item: Option<StructuralItem<'_>>) -> Option<[u8; 32]> {
    let chunks = item?.byte_chunks()?;
    let mut digest = [0; 32];
    let mut bytes = chunks.flatten().copied();
    for slot in &mut digest {
        *slot = bytes.next()?;
    }
    bytes.next().is_none().then_some(digest)
}

fn stop(reason: ConversionReason, offset: u64) -> ConversionError {
    ConversionStop { reason, offset }.into()
}

fn physical(error: impl thin_rust_error::NativeError + 'static) -> ConversionError {
    match purrdf_lex::allocation::try_boxed(error) {
        Ok(cause) => ConversionError::Physical(cause),
        Err(cause) => ConversionError::Allocation(cause),
    }
}

impl thin_rust_error::StructuredError for ConversionReason {
    thin_rust_error::error_visit! {
        SourceDamaged => "conversion-source-damaged" {},
        SourceNotDecodable => "conversion-source-not-decodable" {},
        UnrepresentableTerm => "conversion-unrepresentable-term" {},
        UnrepresentableFrame => "conversion-unrepresentable-frame" {},
        SourceNotDeterministic => "conversion-source-not-deterministic" {},
        SourceExceedsCapacity => "conversion-source-exceeds-capacity" {},
        ContentMismatch => "conversion-content-mismatch" {},
    }
}

impl thin_rust_error::StructuredError for ConversionStop {
    thin_rust_error::error_visit! {
        @record self { reason, offset } => "conversion-stop" {
            "reason" => Record(&self.reason),
            "offset" => ByteCount(u128::from(self.offset)),
        }
    }
}

impl thin_rust_error::StructuredError for ConversionError {
    thin_rust_error::error_visit! {
        Stopped(stop) => "conversion-stopped" { "stop" => Record(stop) },
        ReadStopped(stop) => "conversion-read-stopped" { "stop" => Cause(stop) },
        Physical(cause) => "conversion-physical" { "cause" => Cause(&**cause) },
        Allocation(cause) => "conversion-allocation" { "cause" => Cause(cause) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::writer::Writer;
    use purrdf_hash::hex::Lower;
    use purrdf_lex::cbor::Value;

    fn map(entries: Vec<(&str, Value)>) -> Value {
        Value::Map(
            entries
                .into_iter()
                .map(|(key, value)| (key.into(), value))
                .collect(),
        )
    }

    fn term(kind: u64, value: &str) -> Value {
        map(vec![("k", kind.into()), ("v", value.into())])
    }

    fn row(object: u64) -> Value {
        Value::Array(vec![0_u64.into(), 1_u64.into(), object.into()])
    }

    fn triple(subject: u64, predicate: u64, object: u64) -> Value {
        map(vec![
            ("k", 3_u64.into()),
            (
                "tt",
                Value::Array(vec![subject.into(), predicate.into(), object.into()]),
            ),
        ])
    }

    fn target(kind: &str, field: &str, value: Value) -> Value {
        map(vec![("kind", kind.into()), (field, value)])
    }

    fn source_offsets(source: &[u8]) -> Vec<u64> {
        let mut items = ConversionItems::new(source);
        std::iter::from_fn(|| items.next())
            .map(|item| match item {
                ConversionItem::Complete { extent, .. }
                | ConversionItem::Unframed { extent, .. } => extent.start,
            })
            .collect()
    }

    fn expect_stop(
        source: &[u8],
        capacity: ConversionCapacity,
        reason: ConversionReason,
        offset: u64,
    ) {
        let expected = ConversionStop { reason, offset };
        let result = convert(source, capacity);
        assert!(
            matches!(result, Err(ConversionError::Stopped(stop)) if stop == expected),
            "expected {expected:?}, got {result:?}",
        );
    }

    #[test]
    fn streamable_footer_replaces_an_earlier_index_and_leaves_later_blob_in_tail() {
        for adjacent in [false, true] {
            let mut writer = Writer::with_layout("generic", Some("streamable"));
            let first = writer.add_terms(&[crate::model::Term::iri("https://example.org/first")]);
            writer.add_terms(&[crate::model::Term::iri("https://example.org/second")]);
            // This checkpoint accurately describes a prefix and is legal in
            // an accretive segment, but cannot be its final streamable footer.
            writer.add_frame(
                "index",
                Some(map(vec![
                    ("count", 1_u64.into()),
                    ("head", Value::Bytes(first)),
                ])),
                None,
                None,
                None,
            );
            if adjacent {
                writer.add_index();
            }
            writer.add_blob(b"not catalogued in the tail", None, None);
            let source = writer.into_bytes();
            if adjacent {
                convert(&source, ConversionCapacity::default()).unwrap();
            } else {
                expect_stop(
                    &source,
                    ConversionCapacity::default(),
                    ConversionReason::SourceDamaged,
                    0,
                );
            }
        }
    }

    #[test]
    fn streamable_layout_respects_withheld_footers_and_opener_capacity() {
        let mut capacity = ConversionCapacity::default();
        let mut writer = Writer::with_layout("generic", Some("streamable"));
        let opener_only = Writer::with_layout("generic", Some("streamable")).into_bytes();
        capacity.read.payload.stored_bytes_per_frame = opener_only.len() as u64 - 1;
        expect_stop(
            &opener_only,
            capacity,
            ConversionReason::SourceExceedsCapacity,
            0,
        );
        capacity.read.payload.stored_bytes_per_frame += 1;
        expect_stop(&opener_only, capacity, ConversionReason::SourceDamaged, 0);

        writer.add_terms(&[crate::model::Term::iri("https://example.org/term")]);
        writer.add_index();
        let mut source = writer.into_bytes();
        capacity = ConversionCapacity::default();
        capacity.read.items = 2;
        expect_stop(
            &source,
            capacity,
            ConversionReason::SourceExceedsCapacity,
            source_offsets(&source)[2],
        );
        convert(&source, ConversionCapacity::default()).unwrap();
        // Framing proves a torn suffix is not an intact footer even when the
        // item cannot itself be admitted. No such proof exists above.
        source.truncate(source.len() - 1);
        expect_stop(&source, capacity, ConversionReason::SourceDamaged, 0);
    }

    #[test]
    fn streamable_decoded_capacity_at_eof_cannot_hide_an_earlier_layout_stop() {
        use crate::model::Term;

        let large_term = Term::iri(format!("https://example.org/{}", "x".repeat(512)));
        let mut writer = Writer::with_layout("generic", Some("streamable"));
        writer.add_terms(std::slice::from_ref(&large_term));
        let missing_footer = writer.to_bytes();
        let frame_offset = usize::try_from(source_offsets(&missing_footer)[1]).unwrap();
        let mut invalid_kind =
            cbor::decode(&missing_footer[frame_offset..], cbor::Limits::default()).unwrap();
        let Value::Map(entries) = &mut invalid_kind else {
            panic!("expected a generation 1 frame map");
        };
        let (_, kind) = entries
            .iter_mut()
            .find(|(key, _)| *key == Value::from("t"))
            .unwrap();
        *kind = 0_u64.into();
        let mut invalid_footer = missing_footer[..frame_offset].to_vec();
        invalid_footer.extend(cbor::encode(&invalid_kind));
        let mut next_segment = missing_footer.clone();
        next_segment.extend(Writer::new("generic").into_bytes());
        writer.add_index();
        let possible_footer = writer.into_bytes();

        let mut writer = Writer::with_layout("generic", Some("streamable"));
        writer.add_terms(&[Term::iri("https://example.org/term")]);
        writer.add_index();
        writer.add_terms(&[large_term]);
        let refused_tail = writer.into_bytes();

        for per_frame in [false, true] {
            let mut capacity = ConversionCapacity::default();
            if per_frame {
                capacity.read.payload.decoded_bytes_per_frame = 256;
            } else {
                capacity.read.payload.decoded_bytes_per_read = 256;
            }
            expect_stop(
                &missing_footer,
                capacity,
                ConversionReason::SourceDamaged,
                0,
            );
            expect_stop(
                &invalid_footer,
                capacity,
                ConversionReason::SourceDamaged,
                0,
            );
            expect_stop(&next_segment, capacity, ConversionReason::SourceDamaged, 0);
            expect_stop(
                &possible_footer,
                capacity,
                ConversionReason::SourceExceedsCapacity,
                source_offsets(&possible_footer)[1],
            );
            expect_stop(
                &refused_tail,
                capacity,
                ConversionReason::SourceExceedsCapacity,
                source_offsets(&refused_tail)[3],
            );
        }
        convert(&possible_footer, ConversionCapacity::default()).unwrap();
        convert(&refused_tail, ConversionCapacity::default()).unwrap();

        let offsets = source_offsets(&refused_tail);
        let ending_at_footer = &refused_tail[..usize::try_from(offsets[3]).unwrap()];
        let mut items = ConversionItems::new(ending_at_footer);
        let _ = items.next();
        let Some(ConversionItem::Complete { fields, .. }) = items.next() else {
            panic!("expected a complete inline terms frame");
        };
        let terms_bytes = fields.get("d").unwrap().unwrap().encoded().len();
        let mut capacity = ConversionCapacity::default();
        capacity.read.payload.decoded_bytes_per_read = terms_bytes as u64;
        expect_stop(
            ending_at_footer,
            capacity,
            ConversionReason::SourceExceedsCapacity,
            offsets[2],
        );
        convert(ending_at_footer, ConversionCapacity::default()).unwrap();
    }

    #[test]
    fn streamable_catalog_uses_s1_quad_positions_before_p9_refuses_the_row() {
        let bytes = b"catalogue via a quoted subject";
        let digest = super::super::blobs::digest_text(blake3::hash(bytes).as_bytes());
        for (subject, catalog_first) in [(3, true), (3, false), (2, true), (4, true), (4, false)] {
            let mut writer = Writer::with_layout("generic", Some("streamable"));
            let mut terms = vec![
                term(2, "manifestation"),
                term(0, crate::stream::DIGEST),
                term(1, &digest),
                triple(0, 1, 2),
            ];
            if subject == 4 {
                terms.push(triple(3, 1, 2));
            }
            writer.add_frame("terms", Some(Value::Array(terms)), None, None, None);
            if !catalog_first {
                writer.add_blob(bytes, None, None);
            }
            writer.add_quads(&[(subject, 1, 2, None)]);
            if catalog_first {
                writer.add_blob(bytes, None, None);
            }
            writer.add_index();
            let source = writer.into_bytes();
            let (reason, offset) = match (subject, catalog_first) {
                (3, true) => (
                    ConversionReason::UnrepresentableTerm,
                    source_offsets(&source)[2],
                ),
                (4, true) => (
                    ConversionReason::UnrepresentableTerm,
                    source_offsets(&source)[1],
                ),
                _ => (ConversionReason::SourceDamaged, 0),
            };
            expect_stop(&source, ConversionCapacity::default(), reason, offset);
        }
    }

    #[test]
    fn streamable_catalog_retains_recognized_s1_terms_without_p9_images() {
        use ConversionReason::{SourceDamaged, UnrepresentableTerm};

        let bytes = b"catalogue from legacy term evidence";
        let digest = super::super::blobs::digest_text(blake3::hash(bytes).as_bytes());
        let cases = [
            (
                map(vec![("k", 3_u64.into())]),
                false,
                (3, 1, 2, None),
                UnrepresentableTerm,
            ),
            (
                map(vec![("k", 3_u64.into()), ("rf", 0_u64.into())]),
                true,
                (3, 1, 2, None),
                UnrepresentableTerm,
            ),
            (triple(0, 1, 4), false, (3, 1, 2, None), SourceDamaged),
            (
                map(vec![("k", 0_u64.into())]),
                false,
                (3, 1, 2, None),
                UnrepresentableTerm,
            ),
            (
                map(vec![
                    ("k", 1_u64.into()),
                    ("v", digest.as_str().into()),
                    ("l", "en".into()),
                    ("dt", 1_u64.into()),
                ]),
                false,
                (0, 1, 3, None),
                UnrepresentableTerm,
            ),
        ];
        for (legacy_term, reify, quad, term_reason) in cases {
            for catalog_first in [false, true] {
                let mut writer = Writer::with_layout("generic", Some("streamable"));
                writer.add_frame(
                    "terms",
                    Some(Value::Array(vec![
                        term(2, "manifestation"),
                        term(0, crate::stream::DIGEST),
                        term(1, &digest),
                        legacy_term.clone(),
                    ])),
                    None,
                    None,
                    None,
                );
                if reify {
                    writer.add_reifies(&[(0, (0, 1, 2), None)]);
                }
                if !catalog_first {
                    writer.add_blob(bytes, None, None);
                }
                writer.add_quads(&[quad]);
                if catalog_first {
                    writer.add_blob(bytes, None, None);
                }
                writer.add_index();
                let source = writer.into_bytes();
                let (reason, offset) = if catalog_first {
                    (term_reason, source_offsets(&source)[1])
                } else {
                    (SourceDamaged, 0)
                };
                expect_stop(&source, ConversionCapacity::default(), reason, offset);
            }
        }
    }

    #[test]
    fn streamable_catalog_resolves_ids_past_a_refused_dictionary_slot() {
        let bytes = b"catalogue after invalid term";
        let name = super::super::blobs::digest_text(blake3::hash(bytes).as_bytes());
        let mut writer = Writer::with_layout("generic", Some("streamable"));
        writer.add_frame(
            "terms",
            Some(Value::Array(vec![
                Value::Null,
                term(2, "manifestation"),
                term(0, crate::stream::DIGEST),
                term(1, &name),
            ])),
            None,
            None,
            None,
        );
        writer.add_quads(&[(1, 2, 3, None)]);
        writer.add_blob(bytes, None, None);
        writer.add_index();
        let source = writer.into_bytes();
        expect_stop(
            &source,
            ConversionCapacity::default(),
            ConversionReason::UnrepresentableTerm,
            source_offsets(&source)[1],
        );
    }

    #[test]
    fn streamable_layout_retains_valid_catalog_evidence_in_a_refused_item() {
        let bytes = b"catalogue witness";
        let digest = super::super::blobs::digest_text(blake3::hash(bytes).as_bytes());
        for described_before_blob in [false, true] {
            let mut writer = Writer::with_layout("generic", Some("streamable"));
            writer.add_frame(
                "terms",
                Some(Value::Array(vec![
                    term(2, "manifestation"),
                    term(0, crate::stream::DIGEST),
                    term(1, &digest),
                ])),
                None,
                None,
                None,
            );
            if !described_before_blob {
                writer.add_blob(bytes, None, None);
            }
            writer.add_frame(
                "quads",
                Some(Value::Array(vec![Value::Null, row(2)])),
                None,
                None,
                None,
            );
            if described_before_blob {
                writer.add_blob(bytes, None, None);
            }
            writer.add_index();
            let source = writer.into_bytes();
            let (reason, offset) = if described_before_blob {
                (
                    ConversionReason::UnrepresentableFrame,
                    source_offsets(&source)[2],
                )
            } else {
                (ConversionReason::SourceDamaged, 0)
            };
            expect_stop(&source, ConversionCapacity::default(), reason, offset);
        }
    }

    #[test]
    fn streamable_snapshot_checks_embedded_blobs_after_its_relative_quads() {
        let bytes = b"snapshot blob";
        let digest = blake3::hash(bytes);
        let name = super::super::blobs::digest_text(digest.as_bytes());
        for described in [false, true] {
            let mut writer = Writer::with_layout("generic", Some("streamable"));
            writer.add_terms(&[crate::model::Term::iri("https://example.org/earlier-term")]);
            let snapshot = map(vec![
                (
                    "terms",
                    Value::Array(vec![
                        term(2, "snapshot"),
                        term(0, crate::stream::DIGEST),
                        term(1, &name),
                    ]),
                ),
                (
                    "quads",
                    Value::Array(if described { vec![row(2)] } else { Vec::new() }),
                ),
                (
                    "blobs",
                    Value::Map(vec![(
                        Value::Bytes(digest.as_bytes().to_vec()),
                        Value::Bytes(bytes.to_vec()),
                    )]),
                ),
            ]);
            writer.add_frame("snapshot", Some(snapshot), None, None, None);
            writer.add_index();
            let source = writer.into_bytes();
            if described {
                convert(&source, ConversionCapacity::default()).unwrap();
            } else {
                expect_stop(
                    &source,
                    ConversionCapacity::default(),
                    ConversionReason::SourceDamaged,
                    0,
                );
            }
        }
    }

    #[test]
    fn index_payload_shape_and_durability_claims_have_distinct_stops() {
        let offset = Writer::new("generic").into_bytes().len() as u64;
        for (payload, expected) in [
            (
                Value::Array(Vec::new()),
                Some(ConversionReason::SourceNotDecodable),
            ),
            (map(vec![("count", 0_u64.into())]), None),
            (
                map(vec![("count", 1_u64.into())]),
                Some(ConversionReason::SourceDamaged),
            ),
        ] {
            let mut writer = Writer::new("generic");
            writer.add_frame("index", Some(payload), None, None, None);
            let result = convert(&writer.into_bytes(), ConversionCapacity::default());
            if let Some(reason) = expected {
                let expected = ConversionStop { reason, offset };
                assert!(matches!(result, Err(ConversionError::Stopped(stop)) if stop == expected));
            } else {
                result.unwrap();
            }
        }
    }

    #[test]
    fn index_checkpoints_can_repeat_and_revisit_earlier_prefixes() {
        for broken in [false, true] {
            let mut writer = Writer::new("generic");
            let ids: Vec<_> = (0..7).map(|_| writer.add_meta(map(Vec::new()))).collect();
            for (ordinal, count) in [0usize, 7, 4, 4, 2, 6].into_iter().enumerate() {
                let mut root = crate::mmr::root(&ids[..count]);
                if broken && ordinal == 5 {
                    root[0] ^= 1;
                }
                let mut claims = vec![
                    ("count", (count as u64).into()),
                    ("mmr", Value::Bytes(root)),
                ];
                if count != 0 {
                    claims.push(("head", Value::Bytes(ids[count - 1].clone())));
                }
                writer.add_frame("index", Some(map(claims)), None, None, None);
            }
            let bytes = writer.into_bytes();
            if broken {
                let last = source_offsets(&bytes).last().copied().unwrap();
                expect_stop(
                    &bytes,
                    ConversionCapacity::default(),
                    ConversionReason::SourceDamaged,
                    last,
                );
            } else {
                convert(&bytes, ConversionCapacity::default()).unwrap();
            }
        }
    }

    #[test]
    fn physical_decode_failure_survives_an_exhausted_read_allowance() {
        let mut capacity = ConversionCapacity::default();
        capacity.read.payload.decoded_bytes_per_read = 0;
        let mut fold = SourceFold::default();
        let damaged = |cause| {
            Err(PayloadError::Damaged(PayloadCause::DecodedCbor {
                actual: 1,
                cause: Box::new(cause),
            }))
        };
        let allocation = Vec::<u8>::new().try_reserve(usize::MAX).unwrap_err();
        assert!(matches!(
            fold.account_decoded(Err(allocation.clone().into()), 7, capacity),
            Err(ConversionError::Allocation(cause)) if cause == allocation
        ));
        let refusal = cbor::DecodeError::allocation(allocation, 0);
        assert!(matches!(
            fold.account_decoded(damaged(refusal.clone()), 7, capacity),
            Err(ConversionError::Physical(error)) if matches!(
                (&*error as &dyn Error).downcast_ref::<PayloadError>(),
                Some(PayloadError::Damaged(PayloadCause::DecodedCbor { cause, .. }))
                    if **cause == refusal
            )
        ));

        let malformed = StructuralItem::parse(&[0xff], cbor::Limits::DEFAULT).unwrap_err();
        assert!(matches!(
            fold.account_decoded(damaged(malformed), 7, capacity),
            Err(ConversionError::Stopped(ConversionStop {
                reason: ConversionReason::SourceExceedsCapacity,
                offset: 7
            }))
        ));
    }

    #[test]
    fn a_broken_source_link_precedes_a_refused_transform_after_capacity() {
        let header = Writer::new("generic").into_bytes();
        let offset = header.len() as u64;
        let Some(ConversionItem::Complete { fields, .. }) = ConversionItems::new(&header).next()
        else {
            panic!("the source starts with a complete writer header");
        };
        let head = digest_field(field(fields, "id", 0).unwrap()).unwrap();
        for (prev, invalid_transform, decoded_limit, reason) in [
            (head, true, u64::MAX, ConversionReason::SourceNotDecodable),
            ([0; 32], true, u64::MAX, ConversionReason::SourceDamaged),
            ([0; 32], false, 0, ConversionReason::SourceExceedsCapacity),
        ] {
            let mut frame = vec![
                ("t".into(), "terms".into()),
                ("prev".into(), Value::Bytes(prev.to_vec())),
                ("d".into(), Value::Array(Vec::new())),
            ];
            if invalid_transform {
                frame.push(("x".into(), 0_u64.into()));
            }
            let id = crate::wire::content_id(&frame);
            frame.push(("id".into(), Value::Bytes(id)));
            let mut source = header.clone();
            source.extend(cbor::encode(&Value::Map(frame)));
            let mut capacity = ConversionCapacity::default();
            capacity.read.payload.decoded_bytes_per_frame = decoded_limit;
            let expected = ConversionStop { reason, offset };
            assert!(matches!(
                convert(&source, capacity),
                Err(ConversionError::Stopped(stop)) if stop == expected
            ));
        }
    }

    #[test]
    fn conversion_publishes_only_the_verified_result_and_proof() {
        let mut writer = Writer::new("generic");
        writer.add_blob(b"nine lives", Some("text/plain"), None);
        let source = writer.into_bytes();

        let converted = convert(&source, ConversionCapacity::default()).unwrap();
        assert_ne!(converted.result, source);
        assert_eq!(&converted.result[..4], &[0x87, 1, 2, 3]);
        assert_eq!(converted.proof.source_segments, 1);
        assert_eq!(converted.proof.source_signatures, 0);
        assert_eq!(
            converted.proof.source_bytes,
            blake3::derive_key(SOURCE_BYTES_CONTEXT, &source)
        );
        assert_eq!(
            read_result(
                &converted.result,
                ConversionCapacity::default(),
                ResultBytes::Supplied,
                None
            )
            .unwrap(),
            converted.proof.content
        );
        assert!(
            verify_conversion_proof(
                &source,
                &converted.result,
                converted.proof,
                ConversionCapacity::default()
            )
            .unwrap()
            .holds()
        );
    }

    #[test]
    fn holder_counts_later_segments_and_signatures_after_a_mapping_refusal() {
        let mut writer = Writer::new("generic");
        let literal = map(vec![
            ("k", 1_u64.into()),
            ("v", "x".into()),
            ("dir", "ltr".into()),
        ]);
        writer.add_frame("terms", Some(Value::Array(vec![literal])), None, None, None);
        let mut source = writer.into_bytes();
        source.push(0xf6); // The generation 1 reader diagnoses this complete non-map and continues.

        let mut writer = Writer::new("generic");
        writer.add_blob(b"counted", None, None);
        let tail = writer.into_bytes();
        let capacity = ConversionCapacity::default();
        let converted = convert(&tail, capacity).unwrap();
        let frame = usize::try_from(source_offsets(&tail)[1]).unwrap();
        source.extend_from_slice(&tail[..frame]);
        let mut signed_frame = cbor::decode(&tail[frame..], cbor::Limits::default()).unwrap();
        let Value::Map(fields) = &mut signed_frame else {
            panic!("expected a blob frame");
        };
        fields.push(("sig".into(), Value::Null));
        source.extend(cbor::encode(&signed_frame));
        expect_stop(
            &source,
            capacity,
            ConversionReason::UnrepresentableTerm,
            source_offsets(&source)[1],
        );
        let proof = ConversionProof {
            source_bytes: blake3::derive_key(SOURCE_BYTES_CONTEXT, &source),
            source_segments: 2,
            source_signatures: 1,
            ..converted.proof
        };
        let checks = verify_conversion_proof(&source, &converted.result, proof, capacity).unwrap();
        assert!(checks.source_bytes.holds() && checks.source_structure.holds());
        assert!(checks.result_content.holds() && !checks.mapped_content.holds());
        source.push(0x81);
        let torn = verify_conversion_proof(&source, &converted.result, proof, capacity).unwrap();
        assert!(!torn.source_structure.holds());
    }

    #[test]
    fn proof_verification_reports_tampered_source_and_result_independently() {
        let mut first = Writer::new("generic");
        first.add_blob(b"nine lives", Some("text/plain"), None);
        let first_source = first.into_bytes();
        let first = convert(&first_source, ConversionCapacity::default()).unwrap();
        let constrained = ConversionCapacity {
            labelled_lines: 0,
            ..ConversionCapacity::default()
        };
        let limited =
            verify_conversion_proof(&first_source, &first.result, first.proof, constrained)
                .unwrap();
        assert!(limited.source_bytes.holds() && limited.source_structure.holds());
        assert!(!limited.result_content.holds() && !limited.mapped_content.holds());
        for unopened in [&[][..], first_source.as_slice()] {
            let checks = verify_conversion_proof(
                &first_source,
                unopened,
                first.proof,
                ConversionCapacity::default(),
            )
            .unwrap();
            assert_eq!(checks.result_content, ConversionProofCheck::Fails);
            assert!(
                checks.source_bytes.holds()
                    && checks.source_structure.holds()
                    && checks.mapped_content.holds()
            );
        }

        let mut second = Writer::new("generic");
        second.add_blob(b"eight lives", Some("text/plain"), None);
        let second_source = second.into_bytes();
        let second = convert(&second_source, ConversionCapacity::default()).unwrap();

        let changed_result = verify_conversion_proof(
            &first_source,
            &second.result,
            first.proof,
            ConversionCapacity::default(),
        )
        .unwrap();
        assert_eq!(
            changed_result,
            ConversionProofChecks {
                source_bytes: ConversionProofCheck::Holds,
                source_structure: ConversionProofCheck::Holds,
                result_content: ConversionProofCheck::Fails,
                mapped_content: ConversionProofCheck::Holds,
            }
        );

        let changed_source = verify_conversion_proof(
            &second_source,
            &first.result,
            first.proof,
            ConversionCapacity::default(),
        )
        .unwrap();
        assert_eq!(
            changed_source,
            ConversionProofChecks {
                source_bytes: ConversionProofCheck::Fails,
                source_structure: ConversionProofCheck::Holds,
                result_content: ConversionProofCheck::Holds,
                mapped_content: ConversionProofCheck::Fails,
            }
        );

        let wrong_counts = verify_conversion_proof(
            &first_source,
            &first.result,
            ConversionProof {
                source_segments: first.proof.source_segments + 1,
                ..first.proof
            },
            ConversionCapacity::default(),
        )
        .unwrap();
        assert_eq!(
            wrong_counts,
            ConversionProofChecks {
                source_bytes: ConversionProofCheck::Holds,
                source_structure: ConversionProofCheck::Fails,
                result_content: ConversionProofCheck::Holds,
                mapped_content: ConversionProofCheck::Holds,
            }
        );
    }

    #[test]
    fn frame_target_hides_equal_rows_in_other_frames_but_not_different_rows() {
        let mut writer = Writer::new("generic");
        writer.add_frame(
            "terms",
            Some(Value::Array(vec![
                term(2, "s"),
                term(0, "urn:p"),
                term(0, "urn:one"),
                term(0, "urn:two"),
            ])),
            None,
            None,
            None,
        );
        let selected =
            writer.add_frame("quads", Some(Value::Array(vec![row(2)])), None, None, None);
        writer.add_frame(
            "quads",
            Some(Value::Array(vec![row(2), row(3)])),
            None,
            None,
            None,
        );
        writer.add_suppress(
            vec![target("frame", "id", Value::Bytes(selected))],
            None,
            None,
        );

        convert(&writer.into_bytes(), ConversionCapacity::default()).unwrap();
    }

    #[test]
    fn term_target_compares_literals_after_datatype_defaulting() {
        let literal = |entries| map(entries);
        let mut writer = Writer::new("generic");
        writer.add_frame(
            "terms",
            Some(Value::Array(vec![
                term(2, "s"),
                term(0, "urn:p"),
                term(0, purrdf_xsd::datatype::XSD_STRING),
                term(1, "text"),
                literal(vec![
                    ("k", 1_u64.into()),
                    ("v", "text".into()),
                    ("dt", 2_u64.into()),
                ]),
                term(0, purrdf_iri::vocab::rdf::LANG_STRING),
                literal(vec![
                    ("k", 1_u64.into()),
                    ("v", "text".into()),
                    ("l", "en".into()),
                ]),
                literal(vec![
                    ("k", 1_u64.into()),
                    ("v", "text".into()),
                    ("l", "en".into()),
                    ("dt", 5_u64.into()),
                ]),
                term(0, purrdf_iri::vocab::rdf::DIR_LANG_STRING),
                literal(vec![
                    ("k", 1_u64.into()),
                    ("v", "text".into()),
                    ("l", "en".into()),
                    ("dir", "ltr".into()),
                ]),
                literal(vec![
                    ("k", 1_u64.into()),
                    ("v", "text".into()),
                    ("l", "en".into()),
                    ("dir", "ltr".into()),
                    ("dt", 8_u64.into()),
                ]),
                term(0, "http://www.w3.org/2001/XMLSchema#integer"),
                literal(vec![
                    ("k", 1_u64.into()),
                    ("v", "text".into()),
                    ("dt", 11_u64.into()),
                ]),
            ])),
            None,
            None,
            None,
        );
        writer.add_frame(
            "quads",
            Some(Value::Array(vec![
                row(3),
                row(4),
                row(6),
                row(7),
                row(9),
                row(10),
                row(12),
            ])),
            None,
            None,
            None,
        );
        writer.add_suppress(
            [3_u64, 6, 9]
                .into_iter()
                .map(|id| target("term", "id", id.into()))
                .collect(),
            None,
            None,
        );

        convert(&writer.into_bytes(), ConversionCapacity::default()).unwrap();
    }

    #[test]
    fn term_target_matches_a_reified_whole_triple_but_not_a_different_triple() {
        let mut writer = Writer::new("generic");
        writer.add_frame(
            "terms",
            Some(Value::Array(vec![
                term(2, "reifier"),
                term(2, "subject"),
                term(0, "urn:predicate"),
                term(0, "urn:matched"),
                term(0, "urn:other"),
                triple(1, 2, 3),
            ])),
            None,
            None,
            None,
        );
        writer.add_frame(
            "reifies",
            Some(Value::Array(vec![
                Value::Array(vec![0_u64.into(), 1_u64.into(), 2_u64.into(), 3_u64.into()]),
                Value::Array(vec![0_u64.into(), 1_u64.into(), 2_u64.into(), 4_u64.into()]),
            ])),
            None,
            None,
            None,
        );
        writer.add_suppress(vec![target("term", "id", 5_u64.into())], None, None);

        convert(&writer.into_bytes(), ConversionCapacity::default()).unwrap();
    }

    #[test]
    fn metadata_frame_target_does_not_hide_bytes_held_by_another_frame() {
        let content = b"held in another frame";
        let digest = blake3::hash(content);
        let mut writer = Writer::new("generic");
        let metadata = writer.add_frame(
            "blob",
            None,
            None,
            None,
            Some(map(vec![
                (
                    "digest",
                    format!("blake3:{}", Lower(digest.as_bytes())).into(),
                ),
                ("rep", "full".into()),
            ])),
        );
        writer.add_blob(content, Some("text/plain"), None);
        writer.add_suppress(
            vec![target("frame", "id", Value::Bytes(metadata))],
            None,
            None,
        );

        convert(&writer.into_bytes(), ConversionCapacity::default()).unwrap();
    }

    #[test]
    fn a_digest_only_declaration_shares_visibility_of_the_held_blob_without_metadata() {
        let content = b"inline bytes";
        let digest = Value::Bytes(blake3::hash(content).as_bytes().to_vec());
        for suppressed in [false, true] {
            let mut writer = Writer::new("generic");
            writer.add_frame(
                "blob",
                None,
                None,
                None,
                Some(map(vec![("digest", digest.clone())])),
            );
            writer.add_blob(content, None, None);
            if suppressed {
                writer.add_suppress(vec![target("blob", "digest", digest.clone())], None, None);
            }
            let source = writer.into_bytes();
            let converted = convert(&source, ConversionCapacity::default()).unwrap();
            assert!(
                verify_conversion_proof(
                    &source,
                    &converted.result,
                    converted.proof,
                    ConversionCapacity::default()
                )
                .unwrap()
                .holds()
            );
        }
    }

    #[test]
    fn deeply_nested_term_visibility_uses_bounded_iterative_traversal() {
        let mut terms = vec![term(2, "s"), term(0, "urn:p"), term(0, "urn:needle")];
        let mut object = 2_u64;
        for _ in 0..8_192 {
            terms.push(triple(0, 1, object));
            object = u64::try_from(terms.len() - 1).unwrap();
        }

        let mut writer = Writer::new("generic");
        writer.add_frame("terms", Some(Value::Array(terms)), None, None, None);
        writer.add_frame(
            "quads",
            Some(Value::Array(vec![row(object)])),
            None,
            None,
            None,
        );
        writer.add_suppress(vec![target("term", "id", 2_u64.into())], None, None);

        convert(&writer.into_bytes(), ConversionCapacity::default()).unwrap();
    }

    #[test]
    fn an_extra_triple_component_is_checked_for_damage_before_shape() {
        for (extra, reason) in [
            (None, None),
            (Some(0_u64), Some(ConversionReason::UnrepresentableTerm)),
            (Some(3_u64), Some(ConversionReason::SourceDamaged)),
        ] {
            let mut writer = Writer::new("generic");
            let mut ids = vec![0_u64.into(), 1_u64.into(), 2_u64.into()];
            ids.extend(extra.map(Value::from));
            writer.add_frame(
                "terms",
                Some(Value::Array(vec![
                    term(0, "urn:subject"),
                    term(0, "urn:predicate"),
                    term(0, "urn:object"),
                    map(vec![("k", 3_u64.into()), ("tt", Value::Array(ids))]),
                ])),
                None,
                None,
                None,
            );
            writer.add_frame("quads", Some(Value::Array(vec![row(3)])), None, None, None);
            let source = writer.into_bytes();
            let Some(ConversionItem::Complete { extent, .. }) =
                ConversionItems::new(&source).next()
            else {
                panic!("the source starts with a complete writer header");
            };
            let outcome = convert(&source, ConversionCapacity::default());
            if let Some(reason) = reason {
                let expected = ConversionStop {
                    reason,
                    offset: extent.end,
                };
                assert!(matches!(outcome, Err(ConversionError::Stopped(stop)) if stop == expected));
            } else {
                outcome.unwrap();
            }
        }
    }

    #[test]
    fn result_admission_uses_p7_parity_severity_and_integrity() {
        let source = Writer::new("generic").into_bytes();
        let converted = convert(&source, ConversionCapacity::default()).unwrap();
        let limits = ReadLimits {
            labelling: Some(ReadLabellingLimits::default()),
            ..ReadLimits::default()
        };
        let ReadGraph::Second(mut graph) = v2::read_with_limits(&converted.result, limits).unwrap()
        else {
            panic!("expected the converted generation");
        };
        let parity = graph
            .frame_wire
            .iter_mut()
            .find(|frame| frame.frame_type == Some(v2::FrameType::Parity as u64))
            .unwrap();
        parity.payload = v2::PayloadOutcome::Damaged;
        let offset = parity.offset;
        graph.parity_findings.push(v2::ParityFinding {
            offset,
            kind: v2::ParityFindingKind::Damaged,
        });
        assert!(matches!(
            graph.conversion_read().unwrap(),
            ConversionRead::Verified(_)
        ));
        graph.parity_findings.push(v2::ParityFinding {
            offset,
            kind: v2::ParityFindingKind::ParityMismatch(1),
        });
        assert!(matches!(
            graph.conversion_read().unwrap(),
            ConversionRead::Mismatch
        ));
    }

    #[test]
    fn source_framing_keeps_bounded_working_storage_after_an_item_refusal() {
        let header = Writer::new("generic").into_bytes();
        let mut capacity = ConversionCapacity::default();
        capacity.read.items = 1;
        let peak = |segments| {
            let bytes = header.repeat(segments);
            let window = thin_rust_alloc_probe::CurrentThreadWindow::open();
            let result = convert(&bytes, capacity);
            let measurement = window.close();
            assert!(
                matches!(result, Err(ConversionError::Stopped(ConversionStop {
                reason: ConversionReason::SourceExceedsCapacity, offset
            })) if offset == header.len() as u64)
            );
            measurement.peak_working_bytes
        };
        let short = peak(2);
        let long = peak(64);
        assert!(
            long <= short,
            "two segments used {short} bytes, 64 used {long}"
        );
    }

    #[test]
    fn item_capacity_precedes_source_semantics() {
        let error = convert(
            &[0xff],
            ConversionCapacity {
                read: v2::ReadCapacity {
                    items: 0,
                    ..v2::ReadCapacity::default()
                },
                ..ConversionCapacity::default()
            },
        )
        .unwrap_err();
        assert!(matches!(
            error,
            ConversionError::Stopped(ConversionStop {
                reason: ConversionReason::SourceExceedsCapacity,
                offset: 0
            })
        ));

        let writer = Writer::new("generic");
        let mut source = writer.into_bytes();
        let header_len = source.len();
        let refused_offset = u64::try_from(header_len).unwrap();
        source.extend(cbor::encode(&map(vec![
            ("t", "terms".into()),
            ("t", "quads".into()),
            ("d", Value::Bytes(vec![0; header_len])),
        ])));
        let mut damaged = source.clone();
        let magic = damaged[..header_len]
            .windows(4)
            .position(|field| field == b"GTS1")
            .unwrap();
        damaged[magic + 3] = b'2';

        let mut item_limit = ConversionCapacity::default();
        item_limit.read.items = 1;
        let mut stored_limit = ConversionCapacity::default();
        stored_limit.read.payload.stored_bytes_per_frame = refused_offset;
        for capacity in [item_limit, stored_limit] {
            let error = convert(&source, capacity).unwrap_err();
            assert!(matches!(
                error,
                ConversionError::Stopped(ConversionStop {
                    reason: ConversionReason::SourceExceedsCapacity,
                    offset
                }) if offset == refused_offset
            ));
            let error = convert(&damaged, capacity).unwrap_err();
            assert!(matches!(
                error,
                ConversionError::Stopped(ConversionStop {
                    reason: ConversionReason::SourceDamaged,
                    offset: 0
                })
            ));
        }
    }

    /// A conversion spends one credit across all five labelling runs.
    /// A holder reading the result alone can verify it for less.
    #[test]
    fn an_exhausted_labelling_credit_gives_the_typed_read_stop() {
        let mut writer = Writer::with_layout("generic", Some("streamable"));
        writer.add_frame(
            "terms",
            Some(Value::Array(vec![
                term(0, "https://example.org/subject"),
                term(0, "https://example.org/predicate"),
                term(0, "https://example.org/object"),
            ])),
            None,
            None,
            None,
        );
        writer.add_quads(&[(0, 1, 2, None)]);
        writer.add_index();
        let source = writer.into_bytes();
        let unbounded = convert(&source, ConversionCapacity::default()).unwrap();
        let with = |labelling_units| ConversionCapacity {
            labelling_units: Some(labelling_units),
            ..ConversionCapacity::default()
        };
        #[derive(Debug)]
        struct Cancel;
        impl StopSignal for Cancel {
            fn stopped(&self) -> bool {
                true
            }
        }
        assert!(matches!(
            convert_with_stop(&source, with(0), Some(&Cancel)),
            Err(ConversionError::ReadStopped(v2::ReadStop {
                stopped: v2::ReadStopped::Cancelled,
                ..
            }))
        ));
        assert!(matches!(
            read_result(
                &unbounded.result,
                with(0),
                ResultBytes::Produced,
                Some(&Cancel)
            ),
            Err(ConversionError::ReadStopped(v2::ReadStop {
                stopped: v2::ReadStopped::Cancelled,
                stage: Some(v2::StageTag::KeyInputValidation),
                ..
            }))
        ));
        let (mut low, mut high) = (0, 1_u64 << 20);
        convert(&source, with(high)).expect("a generous credit completes");
        while low < high {
            let middle = low + (high - low) / 2;
            if convert(&source, with(middle)).is_ok() {
                high = middle;
            } else {
                low = middle + 1;
            }
        }
        let exact = high;
        assert!(exact > 0, "the result read labels at least one fold");
        let exact_outcome = convert(&source, with(exact)).unwrap();
        assert_eq!(exact_outcome, unbounded);
        let Err(ConversionError::ReadStopped(stop)) = convert(&source, with(exact - 1)) else {
            panic!("a credit one unit short gives the typed read stop");
        };
        assert!(matches!(
            stop.stopped,
            v2::ReadStopped::Budget {
                resource: v2::BudgetResource::Labelling,
                stage: v2::StageTag::ConverterLabelling
            }
        ));
        assert_eq!(stop.stage, Some(v2::StageTag::ConverterLabelling));
        let proof = exact_outcome.proof;
        let result = &exact_outcome.result;
        assert!(
            verify_conversion_proof(&source, result, proof, with(exact - 1))
                .unwrap()
                .holds()
        );
        assert!(matches!(
            verify_conversion_proof(&source, result, proof, with(0)),
            Err(ConversionError::ReadStopped(v2::ReadStop {
                stopped: v2::ReadStopped::Budget {
                    resource: v2::BudgetResource::Labelling,
                    ..
                },
                ..
            }))
        ));
    }

    /// The verifier reads result bytes it did not produce, so with no credit
    /// named it takes the finite labelling credit of an ordinary whole read;
    /// the converter reading back its own result takes no ceiling. A named
    /// credit governs both.
    #[test]
    fn the_verifier_defaults_to_the_finite_whole_read_credit() {
        let default = ConversionCapacity::default();
        let finite = v2::ReadWork::default().labelling_units;
        assert_ne!(finite, u64::MAX);
        assert_eq!(ResultBytes::Supplied.labelling_credit(default), finite);
        assert_eq!(ResultBytes::Produced.labelling_credit(default), u64::MAX);
        let named = ConversionCapacity {
            labelling_units: Some(7),
            ..default
        };
        assert_eq!(ResultBytes::Supplied.labelling_credit(named), 7);
        assert_eq!(ResultBytes::Produced.labelling_credit(named), 7);
    }
}
