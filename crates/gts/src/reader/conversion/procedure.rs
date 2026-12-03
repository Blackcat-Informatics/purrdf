// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The complete P9 conversion transaction.

use core::fmt;
use std::{collections::TryReserveError, error::Error, io, ops::Range};

use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};
use purrdf_hash::blake3;
use purrdf_lex::cbor::{self, StructuralItem, head};

use crate::{
    FastMap,
    reader::{PayloadError, payload::FixedTransformAdmission},
    v2::{
        self, ContentError, ConversionRead, DetectionCapacity, ReadFailure, ReadGraph,
        ReadLabellingLimits, ReadLimits, SegmentWriteError,
    },
};

use super::{
    ConversionItem, ConversionItems, ConversionPayload, catalog, decode_payload,
    fields::FrameKind,
    file::SourceFile,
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
    /// Limited labelling work for the result read only.
    pub labelling_units: u64,
}

impl Default for ConversionCapacity {
    fn default() -> Self {
        let labelling = ReadLabellingLimits::default();
        Self {
            read: v2::ReadCapacity::default(),
            labelled_lines: labelling.lines_per_fold,
            labelled_bytes_per_read: labelling.bytes_per_read,
            labelling_units: labelling.work.get(),
        }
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
    /// The mapped source fold has the proved content.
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
    /// Allocation, storage or implementation failure outside the semantic result.
    Physical(Box<dyn Error + Send + Sync>),
}

impl fmt::Display for ConversionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stopped(stop) => write!(
                f,
                "conversion stopped at byte {} ({:?})",
                stop.offset, stop.reason
            ),
            Self::Physical(cause) => cause.fmt(f),
        }
    }
}

impl Error for ConversionError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Stopped(_) => None,
            Self::Physical(cause) => Some(cause.as_ref()),
        }
    }
}

impl From<ConversionStop> for ConversionError {
    fn from(stop: ConversionStop) -> Self {
        Self::Stopped(stop)
    }
}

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
    Unframed(Range<u64>),
}

struct SourceRead<'a> {
    digest: [u8; 32],
    items: Vec<SourceItem<'a>>,
    extents: Vec<Range<u64>>,
}

/// Convert one complete first-generation file to a verified canonical v2 file.
///
/// No result or proof is returned until the canonical result has been read and
/// compared with the constructed fold.
pub fn convert(
    source: &[u8],
    capacity: ConversionCapacity,
) -> Result<ConversionOutcome, ConversionError> {
    let first = read_source(source)?;
    let second = read_source(source)?;
    if first.digest != second.digest
        || first.extents.len() != second.extents.len()
        || first.extents != second.extents
    {
        return Err(stop(ConversionReason::SourceNotDeterministic, 0));
    }
    let source_digest = second.digest;

    let (mapped, source_segments, source_signatures) = fold_source(second, source, capacity)?;
    let (result, source_content) = mapped.canonical(|constructed| {
        let mut source_capacity =
            LabellingCapacity::new(capacity.labelled_lines, capacity.labelled_bytes_per_read);
        let source_labels = constructed
            .label(Limit::new(u64::MAX), &mut source_capacity)
            .map_err(map_write_error)?;
        let Some(source_content) = source_labels.content_digest else {
            return Err(stop(ConversionReason::ContentMismatch, 0));
        };

        let mut compact_capacity =
            LabellingCapacity::new(capacity.labelled_lines, capacity.labelled_bytes_per_read);
        let compact_labels = constructed
            .label(Limit::new(u64::MAX), &mut compact_capacity)
            .map_err(map_write_error)?;
        let result = constructed
            .write(&compact_labels, Vec::new())
            .map_err(map_write_error)?;
        Ok((result, source_content))
    })?;

    let result_content = read_result(&result, capacity)?;
    if result_content != source_content {
        return Err(stop(ConversionReason::ContentMismatch, 0));
    }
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
/// Source mapping stops make the source-structure and mapped-content checks
/// false. Physical failures remain errors.
pub fn verify_conversion_proof(
    source: &[u8],
    result: &[u8],
    proof: ConversionProof,
    capacity: ConversionCapacity,
) -> Result<ConversionProofChecks, ConversionError> {
    let source_bytes = blake3::derive_key(SOURCE_BYTES_CONTEXT, source) == proof.source_bytes;
    let result_content = match read_result(result, capacity) {
        Ok(content) => content == proof.content,
        Err(ConversionError::Stopped(_)) => false,
        Err(error @ ConversionError::Physical(_)) => return Err(error),
    };
    let (source_structure, mapped_content) =
        match fold_source(read_source(source)?, source, capacity) {
            Ok((mapped, segments, signatures)) => (
                segments == proof.source_segments && signatures == proof.source_signatures,
                mapped_content_digest(&mapped, capacity)? == proof.content,
            ),
            Err(ConversionError::Stopped(_)) => (false, false),
            Err(error @ ConversionError::Physical(_)) => return Err(error),
        };

    Ok(ConversionProofChecks {
        source_bytes: ConversionProofCheck::from(source_bytes),
        source_structure: ConversionProofCheck::from(source_structure),
        result_content: ConversionProofCheck::from(result_content),
        mapped_content: ConversionProofCheck::from(mapped_content),
    })
}

fn mapped_content_digest(
    mapped: &super::file::MappedFile<'_>,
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

fn read_source(source: &[u8]) -> Result<SourceRead<'_>, ConversionError> {
    let mut cursor = ConversionItems::new(source);
    let mut items = Vec::new();
    let mut extents = Vec::new();
    while let Some(item) = cursor.next() {
        items.try_reserve(1).map_err(physical)?;
        extents.try_reserve(1).map_err(physical)?;
        match item {
            ConversionItem::Complete {
                extent,
                fields,
                header,
                has_signature,
            } => {
                extents.push(extent.clone());
                items.push(SourceItem::Complete(CompleteItem {
                    extent,
                    fields,
                    header,
                    has_signature,
                }));
            }
            ConversionItem::Unframed { extent, failure } => {
                let _structural_cause = failure.cause.kind();
                extents.push(extent.clone());
                items.push(SourceItem::Unframed(extent));
            }
        }
    }
    Ok(SourceRead {
        digest: blake3::derive_key(SOURCE_BYTES_CONTEXT, source),
        items,
        extents,
    })
}

fn fold_source<'a>(
    read: SourceRead<'a>,
    source: &'a [u8],
    capacity: ConversionCapacity,
) -> Result<(super::file::MappedFile<'a>, u64, u64), ConversionError> {
    if read.items.is_empty() {
        return Err(stop(ConversionReason::SourceDamaged, 0));
    }
    let mut file = SourceFile::default();
    let mut current_catalog = FastMap::default();
    let mut previous = None;
    let mut segment_ids: Vec<[u8; 32]> = Vec::new();
    let mut decoded_total = 0_u64;
    let mut segments = 0_u64;
    let mut signatures = 0_u64;
    let mut saw_header = false;
    let layout_stop = first_streamable_layout_violation(&read.items)?;

    for (ordinal, item) in read.items.into_iter().enumerate() {
        let extent = match &item {
            SourceItem::Complete(item) => &item.extent,
            SourceItem::Unframed(extent) => extent,
        };
        let stored = extent.end.saturating_sub(extent.start);
        if ordinal as u64 >= capacity.read.items
            || stored > capacity.read.payload.stored_bytes_per_frame
        {
            return Err(stop(ConversionReason::SourceExceedsCapacity, extent.start));
        }
        let SourceItem::Complete(item) = item else {
            return Err(stop(ConversionReason::SourceDamaged, extent.start));
        };
        let offset = item.extent.start;
        if item.header {
            validate_header(source, &item)?;
            let id = identity(item.fields, &["id"], field(item.fields, "id", offset)?)
                .map_err(|reason| stop(reason, offset))?;
            if layout_stop == Some(offset) {
                return Err(stop(ConversionReason::SourceDamaged, offset));
            }
            current_catalog =
                catalog(item.fields).map_err(|error| classify_decode(&error, offset))?;
            file.header(offset, item.fields)
                .map_err(|error| map_source_error(error, offset))?;
            previous = Some(id);
            segment_ids.clear();
            segments = segments
                .checked_add(1)
                .ok_or_else(|| physical(io::Error::other("source segment count exceeds u64")))?;
            saw_header = true;
            continue;
        }
        if !saw_header {
            return Err(stop(ConversionReason::SourceDamaged, offset));
        }
        if item.fields.major() != head::MAP {
            return Err(stop(ConversionReason::SourceDamaged, offset));
        }
        let kind = frame_kind(item.fields);
        let chain = field(item.fields, "x", offset)?;
        let mut charge = |len| {
            let decoded = u64::try_from(len).unwrap_or(u64::MAX);
            decoded_total = decoded_total.saturating_add(decoded);
            if decoded > capacity.read.payload.decoded_bytes_per_frame
                || decoded_total > capacity.read.payload.decoded_bytes_per_read
            {
                return Err(stop(ConversionReason::SourceExceedsCapacity, offset));
            }
            Ok(())
        };
        let payload = if chain.is_none_or(|chain| chain.array().is_some()) {
            let limit = usize::try_from(capacity.read.payload.decoded_bytes_per_frame)
                .unwrap_or(usize::MAX);
            let mut admission = FixedTransformAdmission::new(limit);
            match decode_payload(
                item.fields,
                &current_catalog,
                matches!(kind, Ok(FrameKind::Blob)),
                &mut admission,
            ) {
                Ok(payload) => {
                    charge(payload.decoded_len())?;
                    Some(payload)
                }
                Err(error @ (PayloadError::Unavailable { .. } | PayloadError::Damaged(_))) => {
                    if let Some(decoded) = error.decoded_extent() {
                        charge(decoded)?;
                    }
                    None
                }
                Err(error) => return Err(map_payload_error(error, offset)),
            }
        } else {
            None
        };
        // The decode attempt above determines the capacity outcome. If no
        // limit refused the item, structural and link damage precede any
        // transform or decoded payload refusal.
        if matches!(kind, Err(ConversionReason::SourceDamaged)) {
            return Err(stop(ConversionReason::SourceDamaged, offset));
        }
        let id = identity(
            item.fields,
            &["id", "sig"],
            field(item.fields, "id", offset)?,
        )
        .map_err(|reason| stop(reason, offset))?;
        let actual_previous = digest_field(field(item.fields, "prev", offset)?);
        if actual_previous.as_ref() != previous.as_ref() {
            return Err(stop(ConversionReason::SourceDamaged, offset));
        }
        let payload = payload.ok_or_else(|| stop(ConversionReason::SourceNotDecodable, offset))?;
        let kind = kind.map_err(|reason| stop(reason, offset))?;
        if kind == FrameKind::Index {
            validate_index(&payload, &segment_ids).map_err(|reason| stop(reason, offset))?;
        }
        file.frame(id, offset, kind, item.fields, payload)
            .map_err(|error| map_source_error(error, offset))?;
        segment_ids.try_reserve(1).map_err(physical)?;
        segment_ids.push(id);
        previous = Some(id);
        if item.has_signature {
            signatures = signatures
                .checked_add(1)
                .ok_or_else(|| physical(io::Error::other("source signature count exceeds u64")))?;
        }
    }
    let mapped = file.map().map_err(map_file_error)?;
    Ok((mapped, segments, signatures))
}

fn first_streamable_layout_violation(
    items: &[SourceItem<'_>],
) -> Result<Option<u64>, ConversionError> {
    let mut active = None;
    let mut last_is_index = false;
    let finish = |active: Option<u64>, last_is_index: bool| active.filter(|_| !last_is_index);
    for item in items {
        let SourceItem::Complete(item) = item else {
            last_is_index = false;
            continue;
        };
        if item.header {
            if let Some(offset) = finish(active, last_is_index) {
                return Ok(Some(offset));
            }
            active = text_equals(
                field(item.fields, "layout", item.extent.start)?,
                "streamable",
            )
            .then_some(item.extent.start);
            last_is_index = false;
        } else {
            last_is_index = field(item.fields, "t", item.extent.start)?
                .is_some_and(|kind| text_equals(Some(kind), "index"));
        }
    }
    Ok(finish(active, last_is_index))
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

fn frame_kind(fields: StructuralItem<'_>) -> Result<FrameKind, ConversionReason> {
    let Some(kind) = fields
        .get("t")
        .map_err(|_| ConversionReason::SourceDamaged)?
    else {
        return Err(ConversionReason::SourceDamaged);
    };
    let Some(chunks) = kind.text_chunks() else {
        return Err(ConversionReason::UnrepresentableFrame);
    };
    let bytes: Vec<u8> = chunks.flatten().copied().collect();
    let Ok(name) = std::str::from_utf8(&bytes) else {
        return Err(ConversionReason::UnrepresentableFrame);
    };
    FrameKind::from_name(name).ok_or(ConversionReason::UnrepresentableFrame)
}

fn identity(
    fields: StructuralItem<'_>,
    excluded: &[&str],
    stored: Option<StructuralItem<'_>>,
) -> Result<[u8; 32], ConversionReason> {
    let Some(stored) = digest_field(stored) else {
        return Err(ConversionReason::SourceDamaged);
    };
    let mut ordinary = blake3::Hasher::new();
    cbor::write_canonical_structural_map(fields, excluded, &mut ordinary)
        .map_err(|_| ConversionReason::SourceDamaged)?;
    let ordinary = *ordinary.finalize().as_bytes();
    if stored == ordinary {
        return Ok(ordinary);
    }
    let mut wide = blake3::Hasher::new();
    cbor::write_canonical_structural_map_wide(fields, excluded, &mut wide)
        .map_err(|_| ConversionReason::SourceDamaged)?;
    let wide = *wide.finalize().as_bytes();
    (stored == wide)
        .then_some(wide)
        .ok_or(ConversionReason::SourceDamaged)
}

fn validate_index(
    payload: &ConversionPayload<'_>,
    preceding: &[[u8; 32]],
) -> Result<(), ConversionReason> {
    let Some(payload) = payload
        .structure()
        .map_err(|_| ConversionReason::SourceNotDecodable)?
    else {
        return Err(ConversionReason::SourceNotDecodable);
    };
    if payload.major() != head::MAP {
        return Err(ConversionReason::SourceNotDecodable);
    }
    let count_field = payload
        .get("count")
        .map_err(|_| ConversionReason::SourceDamaged)?;
    let head_field = payload
        .get("head")
        .map_err(|_| ConversionReason::SourceDamaged)?;
    let mmr_field = payload
        .get("mmr")
        .map_err(|_| ConversionReason::SourceDamaged)?;
    if count_field.is_none() && (head_field.is_some() || mmr_field.is_some()) {
        return Err(ConversionReason::SourceDamaged);
    }
    let Some(count_field) = count_field else {
        return Ok(());
    };
    let Some(count) = integer(Some(count_field)).and_then(|value| usize::try_from(value).ok())
    else {
        return Err(ConversionReason::SourceDamaged);
    };
    if count > preceding.len() {
        return Err(ConversionReason::SourceDamaged);
    }
    if count > 0 {
        let Some(head) = digest_field(head_field) else {
            return Err(ConversionReason::SourceDamaged);
        };
        if head != preceding[count - 1] {
            return Err(ConversionReason::SourceDamaged);
        }
    }
    if let Some(mmr) = mmr_field {
        let Some(mmr) = digest_field(Some(mmr)) else {
            return Err(ConversionReason::SourceDamaged);
        };
        let ids = preceding[..count]
            .iter()
            .map(|id| id.to_vec())
            .collect::<Vec<_>>();
        if crate::mmr::root(&ids).as_slice() != mmr {
            return Err(ConversionReason::SourceDamaged);
        }
    }
    Ok(())
}

fn read_result(result: &[u8], capacity: ConversionCapacity) -> Result<[u8; 32], ConversionError> {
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
            work: Limit::new(capacity.labelling_units),
        }),
    };
    let graph = match v2::read_with_limits(result, limits) {
        Ok(ReadGraph::Second(graph)) => graph,
        Ok(ReadGraph::First(_)) => return Err(stop(ConversionReason::ContentMismatch, 0)),
        Err(error) if result_capacity_failure(&error.failure) => {
            return Err(stop(ConversionReason::SourceExceedsCapacity, 0));
        }
        Err(error) => return Err(ConversionError::Physical(Box::new(error))),
    };
    match graph.conversion_read() {
        ConversionRead::Capacity => Err(stop(ConversionReason::SourceExceedsCapacity, 0)),
        ConversionRead::Mismatch => Err(stop(ConversionReason::ContentMismatch, 0)),
        ConversionRead::Verified(digest) => Ok(digest),
    }
}

fn result_capacity_failure(failure: &ReadFailure) -> bool {
    matches!(
        failure,
        ReadFailure::ItemCapacity(_)
            | ReadFailure::DetectionBytes { .. }
            | ReadFailure::PayloadRefusal(
                v2::PayloadRefusal::StoredSize(_)
                    | v2::PayloadRefusal::DecodedSize(_)
                    | v2::PayloadRefusal::TotalDecoded(_)
            )
            | ReadFailure::Content(ContentError::FormedCapacity(_))
            | ReadFailure::RebuildCapacity(_)
            | ReadFailure::Labelling(_)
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
        Failure::Decode(error) => classify_decode(&error, offset),
        Failure::Allocation(error) => physical(error),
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
    let reason = if error.kind() == cbor::DecodeErrorKind::InvalidUtf8 {
        ConversionReason::UnrepresentableTerm
    } else {
        ConversionReason::SourceDamaged
    };
    stop(reason, offset)
}

fn map_write_error(error: SegmentWriteError) -> ConversionError {
    match error {
        SegmentWriteError::Labelling(_) | SegmentWriteError::SourceLabelling(_) => {
            stop(ConversionReason::SourceExceedsCapacity, 0)
        }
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
    item?.decode().ok()?.as_integer().map(i128::from)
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

fn physical(error: impl Error + Send + Sync + 'static) -> ConversionError {
    ConversionError::Physical(Box::new(error))
}

impl ConversionPayload<'_> {
    fn structure(&self) -> Result<Option<StructuralItem<'_>>, cbor::DecodeError> {
        match self {
            Self::Inline(item) => Ok(*item),
            Self::Transformed(bytes) => {
                StructuralItem::parse(bytes, super::SOURCE_LIMITS).map(Some)
            }
            Self::Blob(_) => Ok(None),
        }
    }
}

impl From<TryReserveError> for ConversionError {
    fn from(error: TryReserveError) -> Self {
        physical(error)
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
        assert_eq!(converted.proof.source_segments, 1);
        assert_eq!(converted.proof.source_signatures, 0);
        assert_eq!(
            converted.proof.source_bytes,
            blake3::derive_key(SOURCE_BYTES_CONTEXT, &source)
        );
        assert_eq!(
            read_result(&converted.result, ConversionCapacity::default()).unwrap(),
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
    fn proof_verification_reports_tampered_source_and_result_independently() {
        let mut first = Writer::new("generic");
        first.add_blob(b"nine lives", Some("text/plain"), None);
        let first_source = first.into_bytes();
        let first = convert(&first_source, ConversionCapacity::default()).unwrap();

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
}
