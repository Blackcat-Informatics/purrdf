// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Reading one frame at a recorded byte offset.
//!
//! A holder that records frame positions as it writes (see
//! [`SegmentWriter::take_frame_positions`](crate::v2::SegmentWriter::take_frame_positions))
//! can read a single frame back without reading the segment around it.

use core::fmt;
use core::num::NonZeroU64;
use std::collections::TryReserveError;
use std::io::{self, Read, Seek, SeekFrom};

use purrdf_lex::cbor::{DecodeErrorKind, Limits, StructuralError, StructuralRange, head};

use super::arrival::Arrival;
use super::content::{Content, ContentChecks, ContentOptions, Input, Value};
use super::dictionary::Values;
use crate::v2::RESYNC_MAX_BYTES;
use crate::v2::{
    DIGEST_LENGTH, FRAME_FIELDS, FormedBudget, FrameField, FrameType, Item, PayloadBudget,
    PayloadDamage, PayloadRefusal, PayloadResourceError, PayloadState, ReadCapacity, ReadFailure,
    StoredState, WireError,
};

/// Structural nesting admitted inside one frame.
const NESTING: usize = crate::v2::NESTING_LIMIT;

/// The term and row state that dictionary-dependent frames are read against.
///
/// Terms and row frames resolve their term identifiers against the dictionary
/// a segment has built so far. Read the segment's terms frames into one
/// `FrameDictionary` in the order they were written, starting with the first,
/// then read row, binding and suppression frames against it. A terms frame
/// whose first identifier does not continue the dictionary is refused with
/// [`FrameAtError::Content`]. Pack, chunk and blob frames need no dictionary.
#[derive(Debug)]
pub struct FrameDictionary {
    registry: NonZeroU64,
    content: Content<'static>,
    values: Values<'static>,
    formed: FormedBudget,
}

impl FrameDictionary {
    /// Begin an empty dictionary for the segment with ordinal `segment`,
    /// written under `registry`, copying at most `formed_bytes` of front-coded
    /// term text in total.
    #[must_use]
    pub fn new(registry: NonZeroU64, segment: u64, formed_bytes: u64) -> Self {
        Self {
            registry,
            content: Content::new(segment, registry),
            values: Values::default(),
            formed: FormedBudget::new(formed_bytes),
        }
    }
}

/// What reading one frame at an offset established.
///
/// A successful read establishes only that this frame is a well-formed
/// envelope of a known type at the offset, that its stored and decoded payload
/// digests and its decoded length match their declarations, and that its
/// content decodes against the supplied dictionary with every unit digest
/// matching.
///
/// It does not establish the frame's chain position: the link to its
/// predecessor, the stored identifier against the chain, and the frame's place
/// in the segment's range are unchecked. It does not establish commit
/// coverage: no commit is consulted, so the frame may lie past the last valid
/// commit or in a damaged region. It does not establish segment-level
/// findings: signatures, parity, profile and canonical claims, sealing,
/// suppression visibility and reference resolution belong to a read of the
/// segment.
#[derive(Debug)]
#[non_exhaustive]
pub struct FrameRead {
    /// Byte offset the frame was read at.
    pub offset: u64,
    /// Encoded length of the frame in bytes.
    pub length: u64,
    /// The frame's type.
    pub frame_type: FrameType,
    /// Length of the verified decoded payload.
    pub decoded_length: u64,
    /// The identifier stored in the frame, unchecked against any chain.
    pub stored_identifier: Option<[u8; DIGEST_LENGTH]>,
    /// Admission findings for the decoded content.
    pub checks: ContentChecks,
}

/// A failure reading one frame at an offset.
#[derive(Debug)]
#[non_exhaustive]
pub enum FrameAtError {
    /// The offset is not inside the source.
    OutOfRange {
        /// The requested offset.
        offset: u64,
        /// The source length.
        length: u64,
    },
    /// The source could not be positioned or read.
    Source(io::Error),
    /// No complete CBOR item of admissible size starts at the offset: the
    /// bytes are not well-formed CBOR, or the source ends inside the item.
    Structure(StructuralError),
    /// A complete item starts at the offset but it is not a frame envelope.
    NotAFrame,
    /// A frame field is longer than the capacity admits.
    Capacity(PayloadRefusal),
    /// The host could not reserve memory for the frame.
    Reserve(TryReserveError),
    /// The payload buffer could not be prepared.
    Resource(PayloadResourceError),
    /// The envelope violates the wire grammar.
    Malformed(WireError),
    /// The frame type is not one this reader holds. The code is present when
    /// the type field is a deterministic unsigned integer.
    UnknownFrameType(Option<u64>),
    /// The stored payload differs from its declared stored check.
    StoredCheck,
    /// The payload is damaged.
    Payload(PayloadDamage),
    /// The payload could not be checked.
    Unchecked(PayloadRefusal),
    /// The frame needs term state; call [`read_frame_at_with`] and supply a
    /// [`FrameDictionary`].
    DictionaryRequired(FrameType),
    /// The content does not decode against the supplied state.
    Content(ReadFailure),
    /// Some unit's bytes differ from its declared digest.
    UnitDigest {
        /// Number of mismatching units.
        mismatches: u64,
    },
}

impl fmt::Display for FrameAtError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutOfRange { offset, length } => {
                write!(f, "offset {offset} is outside the {length}-byte source")
            }
            Self::Source(error) => write!(f, "could not read the GTS v2 source ({error})"),
            Self::Structure(error) => write!(f, "no GTS v2 item starts at the offset ({error})"),
            Self::NotAFrame => f.write_str("the item at the offset is not a GTS v2 frame"),
            Self::Capacity(refusal) => {
                write!(f, "GTS v2 frame field exceeds the capacity ({refusal:?})")
            }
            Self::Reserve(error) => write!(f, "could not reserve memory for the frame ({error})"),
            Self::Resource(error) => error.fmt(f),
            Self::Malformed(error) => error.fmt(f),
            Self::UnknownFrameType(Some(code)) => write!(f, "unknown GTS v2 frame type {code}"),
            Self::UnknownFrameType(None) => f.write_str("the GTS v2 frame type is unreadable"),
            Self::StoredCheck => f.write_str("the stored payload differs from its stored check"),
            Self::Payload(damage) => write!(f, "the GTS v2 payload is damaged ({damage:?})"),
            Self::Unchecked(refusal) => {
                write!(f, "the GTS v2 payload could not be checked ({refusal:?})")
            }
            Self::DictionaryRequired(kind) => {
                write!(f, "a GTS v2 {kind:?} frame needs a term dictionary")
            }
            Self::Content(error) => error.fmt(f),
            Self::UnitDigest { mismatches } => {
                write!(f, "{mismatches} GTS v2 unit(s) differ from their digests")
            }
        }
    }
}

impl std::error::Error for FrameAtError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Source(error) => Some(error),
            Self::Structure(error) => Some(error),
            Self::Reserve(error) => Some(error),
            Self::Resource(error) => Some(error),
            Self::Malformed(error) => Some(error),
            Self::Content(error) => Some(error),
            _ => None,
        }
    }
}

impl purrdf_hash::error::StructuredError for FrameAtError {
    purrdf_hash::error_visit! {
        OutOfRange { offset, length } => "gts-v2-frame-at-range" {
            "offset" => Unsigned(u128::from(*offset)), "length" => ByteCount(u128::from(*length)),
        },
        Source(cause) => "gts-v2-frame-at-source" { "cause" => Cause(cause) },
        Structure(cause) => "gts-v2-frame-at-structure" { "cause" => Cause(cause) },
        NotAFrame => "gts-v2-frame-at-not-a-frame" {},
        Capacity(refusal) => "gts-v2-frame-at-capacity" { "refusal" => Record(refusal) },
        Reserve(cause) => "gts-v2-frame-at-reserve" { "cause" => Cause(cause) },
        Resource(cause) => "gts-v2-frame-at-resource" { "cause" => Cause(cause) },
        Malformed(cause) => "gts-v2-frame-at-malformed" { "cause" => Cause(cause) },
        UnknownFrameType(code) => "gts-v2-frame-at-unknown-type" {
            "code" => Value(code.map_or(
                purrdf_hash::error::ErrorValue::Absent,
                |code| purrdf_hash::error::ErrorValue::Unsigned(u128::from(code)),
            )),
        },
        StoredCheck => "gts-v2-frame-at-stored-check" {},
        Payload(damage) => "gts-v2-frame-at-payload" { "damage" => Record(damage) },
        Unchecked(refusal) => "gts-v2-frame-at-unchecked" { "refusal" => Record(refusal) },
        DictionaryRequired(kind) => "gts-v2-frame-at-dictionary-required" {
            "type" => Unsigned(u128::from(*kind as u8)),
        },
        Content(cause) => "gts-v2-frame-at-content" { "cause" => Cause(cause) },
        UnitDigest { mismatches } => "gts-v2-frame-at-unit-digest" {
            "mismatches" => Unsigned(u128::from(*mismatches)),
        },
    }
}

/// Read and verify the one frame that starts at `offset`, without term state.
///
/// Pack, chunk, blob, recipe, value and external frames, and frames without
/// content, need no dictionary. `emit` receives each arrival the frame yields
/// with the same value a whole read delivers for it. The arrival's `position`
/// is zero and its `segment` is zero: the call does not know the frame's
/// ordinal. Terms, row, binding and suppression frames are refused with
/// [`FrameAtError::DictionaryRequired`]; read them with
/// [`read_frame_at_with`].
///
/// Reading walks the CBOR heads of the one item twice to find its extent and
/// check its fields, skipping string bodies by seek, then reads the frame's
/// bytes once. I/O and memory are proportional to the frame, not the segment.
/// Before anything is allocated the item must be an array of exactly the
/// envelope's field count, with the payload body, content and signature list
/// within `capacity.payload.stored_bytes_per_frame` and every other field
/// within a few thousand bytes; the buffer is therefore at most three stored
/// limits and a small constant, and the walk itself stops that far past the
/// offset. A whole read elides and shape-checks a content or signature list
/// longer than the limit, so this call is stricter than a whole read there.
/// Structural nesting inside the frame is bounded by a fixed 256. Anything
/// else is refused with [`FrameAtError::NotAFrame`] or
/// [`FrameAtError::Capacity`] (including an item longer than the walk's
/// reach) without reserving the declared size. Wrap a slow source in a buffered reader.
///
/// What a successful read does and does not establish is stated on
/// [`FrameRead`].
///
/// # Errors
/// Returns [`FrameAtError`] for an offset outside the source or not at a
/// frame, a malformed or damaged frame, a capacity refusal and a source
/// failure.
pub fn read_frame_at<R: Read + Seek>(
    source: &mut R,
    offset: u64,
    registry: NonZeroU64,
    capacity: ReadCapacity,
    emit: impl FnMut(Arrival, Value<'_>),
) -> Result<FrameRead, FrameAtError> {
    let mut content = Content::new(0, registry);
    let mut values = Values::default();
    let mut formed = FormedBudget::new(capacity.formed_bytes);
    read(
        source,
        offset,
        registry,
        capacity,
        (&mut content, &mut values, &mut formed),
        false,
        emit,
    )
}

/// Read and verify the one frame that starts at `offset` against
/// `dictionary`.
///
/// Behaves as [`read_frame_at`], with the registry taken from the dictionary,
/// and also reads terms, row, binding and suppression frames. A terms frame
/// extends `dictionary`; a read that fails leaves the dictionary as it was
/// except for what a partly admitted terms frame defined. Arrivals carry the
/// dictionary's segment ordinal.
///
/// # Errors
/// As for [`read_frame_at`], and [`FrameAtError::Content`] for a frame that
/// does not decode against the dictionary.
pub fn read_frame_at_with<R: Read + Seek>(
    source: &mut R,
    offset: u64,
    capacity: ReadCapacity,
    dictionary: &mut FrameDictionary,
    emit: impl FnMut(Arrival, Value<'_>),
) -> Result<FrameRead, FrameAtError> {
    let FrameDictionary {
        registry,
        content,
        values,
        formed,
    } = dictionary;
    read(
        source,
        offset,
        *registry,
        capacity,
        (content, values, formed),
        true,
        emit,
    )
}

fn read<R: Read + Seek>(
    source: &mut R,
    offset: u64,
    registry: NonZeroU64,
    capacity: ReadCapacity,
    (content, values, formed): (&mut Content<'_>, &mut Values<'_>, &mut FormedBudget),
    dictionary: bool,
    emit: impl FnMut(Arrival, Value<'_>),
) -> Result<FrameRead, FrameAtError> {
    let bytes = frame_bytes(source, offset, capacity)?;
    let item = Item::first(&bytes)
        .map_err(FrameAtError::Structure)?
        .ok_or(FrameAtError::NotAFrame)?;
    let envelope = item
        .frame()
        .map_err(FrameAtError::Structure)?
        .ok_or(FrameAtError::NotAFrame)?;
    let predecessor = [0; DIGEST_LENGTH];
    let wire = envelope.check_wire(&predecessor, None, registry);
    let Some(kind) = wire.kind else {
        return Err(FrameAtError::UnknownFrameType(wire.frame_type));
    };
    if !dictionary
        && matches!(
            kind,
            FrameType::Terms
                | FrameType::Quads
                | FrameType::ReifierBindings
                | FrameType::Annotations
                | FrameType::EmptyGraphs
                | FrameType::Bindings
                | FrameType::Suppress
        )
    {
        return Err(FrameAtError::DictionaryRequired(kind));
    }
    let mut budget = PayloadBudget::new(capacity.payload);
    let checked = envelope
        .check_prepared(&wire, &mut budget)
        .map_err(FrameAtError::Resource)?;
    if let Some(error) = checked.malformed {
        return Err(FrameAtError::Malformed(error));
    }
    if checked.payload.stored == Some(StoredState::Mismatch) {
        return Err(FrameAtError::StoredCheck);
    }
    let decoded = match checked.payload.state {
        PayloadState::Verified(decoded) => decoded,
        PayloadState::Damaged(damage) => return Err(FrameAtError::Payload(damage)),
        PayloadState::Unchecked(refusal) => return Err(FrameAtError::Unchecked(refusal)),
    };
    let checks = content
        .observe(
            0,
            Input {
                kind,
                content: envelope.read_field(FrameField::Content),
                bytes: &decoded,
            },
            ContentOptions::default(),
            values,
            formed,
            emit,
        )
        .map_err(FrameAtError::Content)?;
    if checks.unit_mismatches != 0 {
        return Err(FrameAtError::UnitDigest {
            mismatches: checks.unit_mismatches,
        });
    }
    Ok(FrameRead {
        offset,
        length: bytes.len() as u64,
        frame_type: kind,
        decoded_length: decoded.len() as u64,
        stored_identifier: envelope.stored_identifier(),
        checks,
    })
}

/// Locate the frame's extent by its CBOR structure, refuse any other shape or
/// an oversized field before allocating, then read exactly the frame's bytes.
fn frame_bytes<R: Read + Seek>(
    source: &mut R,
    offset: u64,
    capacity: ReadCapacity,
) -> Result<Vec<u8>, FrameAtError> {
    let length = source
        .seek(SeekFrom::End(0))
        .map_err(FrameAtError::Source)?;
    if offset >= length {
        return Err(FrameAtError::OutOfRange { offset, length });
    }
    let limits = Limits { max_depth: NESTING };
    let stored_limit = capacity.payload.stored_bytes_per_frame;
    // A frame holds a payload body, a content record and a signature list of
    // at most the stored limit each, and eight small fields. Walking further
    // than that cannot find a frame.
    let reach = stored_limit
        .saturating_mul(3)
        .saturating_add(8 * RESYNC_MAX_BYTES as u64 + 32);
    let scanned = length.min(offset.saturating_add(reach));
    let range = StructuralRange::scan(source, offset, scanned, limits)
        .map_err(|error| {
            // Truncation at the reach, short of the source's end, means the
            // item is longer than any frame the capacity admits.
            if scanned < length && error.kind() == DecodeErrorKind::Truncated {
                FrameAtError::Capacity(PayloadRefusal::StoredSize(reach))
            } else {
                FrameAtError::Structure(error)
            }
        })?
        .ok_or(FrameAtError::OutOfRange { offset, length })?;
    let Some(mut children) = range.array(source).map_err(FrameAtError::Structure)? else {
        return Err(FrameAtError::NotAFrame);
    };
    let mut count = 0;
    while let Some(child) = children.next(source).map_err(FrameAtError::Structure)? {
        if count == FRAME_FIELDS {
            return Err(FrameAtError::NotAFrame);
        }
        let size = child.encoded_len();
        // The payload body, the encoded content and the signature list are
        // bounded by the stored limit; a whole read bounds only the payload
        // body that strictly. Every other field of a frame is a small
        // integer, flag, storage form or digest.
        let (measured, limit) = if count == FrameField::Payload as usize {
            (payload_body(size), stored_limit)
        } else if count == FrameField::Content as usize || count == FrameField::Signatures as usize
        {
            (size, stored_limit)
        } else {
            (size, RESYNC_MAX_BYTES as u64)
        };
        if measured > limit {
            return Err(FrameAtError::Capacity(PayloadRefusal::StoredSize(measured)));
        }
        count += 1;
    }
    if count != FRAME_FIELDS {
        return Err(FrameAtError::NotAFrame);
    }
    let extent = usize::try_from(range.encoded_len())
        .map_err(|_| FrameAtError::Capacity(PayloadRefusal::StoredSize(range.encoded_len())))?;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(extent)
        .map_err(FrameAtError::Reserve)?;
    bytes.resize(extent, 0);
    source
        .seek(SeekFrom::Start(offset))
        .map_err(FrameAtError::Source)?;
    source
        .read_exact(&mut bytes)
        .map_err(FrameAtError::Source)?;
    Ok(bytes)
}

/// The body length of a byte string whose whole encoding is `encoded` bytes,
/// or `encoded` itself when no definite head fits.
fn payload_body(encoded: u64) -> u64 {
    [1, 2, 3, 5, 9]
        .into_iter()
        .filter_map(|width| encoded.checked_sub(width))
        .find(|&body| head::head_len(body) as u64 + body == encoded)
        .unwrap_or(encoded)
}
