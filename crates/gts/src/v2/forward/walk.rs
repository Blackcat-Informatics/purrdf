// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! A header-only structural walk of a generation 2 file.
//!
//! [`walk_structure`] lists the segments of a file and the frames of each
//! segment from frame heads and identifiers alone. Its rustdoc states what the
//! walk establishes and what it does not.

use core::fmt;
use core::num::NonZeroU64;
use std::collections::TryReserveError;
use std::io::{self, Read, Seek, SeekFrom};

use purrdf_lex::cbor::{DecodeErrorKind, Limits, StructuralError, StructuralRange, head};

use crate::v2::fields::wire_head_width;
use crate::v2::link::FrameClass;
use crate::v2::{
    CommitCheck, DIGEST_LENGTH, FRAME_FIELDS, FrameEnvelope, FrameField, FrameType, Header, Item,
    ItemKind, LinkState, MalformedReason, RESYNC_MAX_BYTES, Range, RangeFull, ReadCapacity,
    WireError,
};

/// Structural nesting admitted inside one item.
const NESTING: usize = crate::v2::NESTING_LIMIT;
/// The longest prefix that names an item's kind, in bytes: an array head and
/// a kind.
const PREFIX_LEN: usize = 18;

type Digest = [u8; DIGEST_LENGTH];

/// What the walk checked of a segment's bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Verification {
    /// Structure and identifiers only. No payload byte was read, so payloads
    /// are unverified against their digests.
    StructureOnly,
}

/// One frame found by the walk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct FrameSpan {
    /// Byte offset of the frame's first byte in the input.
    pub offset: u64,
    /// Encoded length of the frame in bytes.
    pub length: u64,
    /// The frame's type.
    pub frame_type: FrameType,
    /// Byte offset of the first stored payload byte.
    pub payload_offset: u64,
    /// Length of the stored payload, which is its compressed length when the
    /// frame stores a compressed payload.
    pub payload_length: u64,
    /// For a commit frame, the number of ordinary frames it covers, counted
    /// from the opener and excluding the commit itself. The commit's count
    /// and root match the identifiers the walk observed.
    pub covers: Option<u64>,
}

/// The kind of an item that closes an indexed segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ClosingKind {
    /// The frame length table.
    Offsets,
    /// The locator that names the closing index.
    Locator,
    /// A snapshot publication locator.
    SnapshotLocator,
}

/// An offsets or locator item found inside a segment. It is delimited and not
/// read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ClosingSpan {
    /// Byte offset of the item's first byte.
    pub offset: u64,
    /// Encoded length of the item in bytes.
    pub length: u64,
    /// Which closing item this is.
    pub kind: ClosingKind,
}

/// One segment found by the walk.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SegmentSpan {
    /// File-relative ordinal of the segment, from zero.
    pub segment: u64,
    /// Byte offset of the opener.
    pub opener_offset: u64,
    /// Encoded length of the opener.
    pub opener_length: u64,
    /// The opener's identifier, recomputed from its bytes.
    pub opener_identifier: Digest,
    /// The opener is a resync opener, as an append writer places before each
    /// segment it adds. Its stored identifier equals the identifier recomputed
    /// from its bytes; the place and the digest of earlier bytes it declares
    /// are not compared with the input.
    pub resync: bool,
    /// The registry version the opener declares.
    pub registry: NonZeroU64,
    /// Exclusive end of the segment: the offset of the next opener or the
    /// input length. `None` when the walk ended inside an item of this
    /// segment, where no end is known.
    pub end: Option<u64>,
    /// At least one commit matched the identifiers walked and no counted frame
    /// follows the last one. Index, parity and closing items after the commit
    /// do not unseal the segment.
    pub sealed: bool,
    /// The number of ordinary frames the last matching commit covers, or zero
    /// when the segment has no commit.
    pub covered: u64,
    /// The offsets and locator items found in the segment, in order.
    pub closing: Vec<ClosingSpan>,
    /// What the walk checked.
    pub verification: Verification,
}

/// How a walk ended without a failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum WalkEnd {
    /// The walk consumed the input exactly at an item boundary.
    Complete {
        /// The number of segments reported.
        segments: u64,
    },
    /// An item starts at `offset` and extends past the end of the input, or
    /// declares a length that does. The walk reported every segment before it.
    /// When the bytes present name the item an opener, the segment before it
    /// ends at `offset`; otherwise the segment that contains the item has no
    /// end. A corrupted length field is indistinguishable from a torn write,
    /// so segments after the item are not examined.
    InsideItem {
        /// Byte offset of the incomplete item.
        offset: u64,
        /// The number of segments reported, including a segment the item
        /// interrupts. A torn opener opens no segment and is not counted.
        segments: u64,
    },
}

/// A failure of the structural walk. The walk fails closed: a construct it
/// cannot read is an error, never skipped.
#[derive(Debug)]
#[non_exhaustive]
pub enum WalkError {
    /// The source could not be positioned or read.
    Source {
        /// Offset of the access.
        offset: u64,
        /// The native cause.
        cause: io::Error,
    },
    /// The bytes at `offset` are not a well-formed CBOR item.
    Structure {
        /// Offset of the item.
        offset: u64,
        /// The native cause.
        cause: StructuralError,
    },
    /// The item at `offset` has no kind this reader holds.
    Opaque {
        /// Offset of the item.
        offset: u64,
        /// The classification failure.
        cause: WireError,
    },
    /// The item at `offset` is a kind the walk does not read.
    Unsupported {
        /// Offset of the item.
        offset: u64,
        /// The item's kind.
        item: ItemKind,
    },
    /// A frame or closing item precedes the first opener.
    BeforeOpener {
        /// Offset of the item.
        offset: u64,
        /// The item's kind.
        item: ItemKind,
    },
    /// The opener violates the header grammar.
    Opener {
        /// Offset of the opener.
        offset: u64,
        /// The first grammar violation.
        cause: WireError,
    },
    /// The opener names a hash algorithm this reader does not hold, so no
    /// identifier can be checked.
    OpenerLinks {
        /// Offset of the opener.
        offset: u64,
        /// The declared hash algorithm code.
        hash_algorithm: NonZeroU64,
    },
    /// The opener is longer than any opener can be.
    OpenerTooLong {
        /// Offset of the opener.
        offset: u64,
        /// Encoded length of the item.
        length: u64,
    },
    /// A resync opener's stored identifier differs from the identifier
    /// recomputed from its bytes.
    OpenerIdentifier {
        /// Offset of the opener.
        offset: u64,
        /// The stored identifier, or `None` when it is not a digest.
        stored: Option<Digest>,
        /// The identifier recomputed from the opener's bytes.
        computed: Digest,
    },
    /// A read the walk needs is longer than this platform can address.
    ReadTooLarge {
        /// Offset of the read.
        offset: u64,
        /// Length of the read in bytes.
        length: u64,
    },
    /// A frame field is longer than the capacity admits.
    FieldTooLong {
        /// Offset of the frame.
        offset: u64,
        /// The element number within the frame.
        field: u8,
        /// Encoded length of the field.
        length: u64,
        /// The longest length admitted.
        limit: u64,
    },
    /// The frame envelope violates the wire grammar.
    Frame {
        /// Ordinal of the segment.
        segment: u64,
        /// Offset of the frame.
        offset: u64,
        /// The first grammar violation, with an offset into the frame's bytes
        /// with its payload body removed.
        cause: WireError,
    },
    /// The frame type is not one the segment's registry holds.
    UnknownFrameType {
        /// Ordinal of the segment.
        segment: u64,
        /// Offset of the frame.
        offset: u64,
        /// The type code.
        code: u64,
    },
    /// The stored identifier differs from the identifier recomputed from the
    /// predecessor and the frame's head fields: the chain is broken or the
    /// frame's head was altered.
    Link {
        /// Ordinal of the segment.
        segment: u64,
        /// Offset of the frame.
        offset: u64,
        /// The identifier stored in the frame.
        stored: Option<Digest>,
        /// The identifier recomputed from the head fields.
        computed: Option<Digest>,
    },
    /// A plain stored payload has a length other than the declared decoded
    /// length, so the identifier does not follow the length the head declares.
    PayloadLength {
        /// Ordinal of the segment.
        segment: u64,
        /// Offset of the frame.
        offset: u64,
        /// The declared decoded length.
        declared: u64,
        /// The stored length found.
        stored: u64,
    },
    /// A commit's count or root differs from the identifiers walked.
    Commit {
        /// Ordinal of the segment.
        segment: u64,
        /// Offset of the commit frame.
        offset: u64,
        /// The count the commit claims.
        claimed: u64,
        /// The number of ordinary frames walked before it.
        observed: u64,
        /// The claimed count equals the observed count.
        count_matches: bool,
        /// The claimed root equals the root of the identifiers walked.
        root_matches: bool,
    },
    /// The input holds more items than the capacity admits.
    ItemLimit {
        /// The configured limit.
        limit: u64,
    },
    /// The host could not reserve memory.
    Reserve(TryReserveError),
    /// A segment holds more positions than a range can count.
    Range(RangeFull),
}

impl fmt::Display for WalkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Source { offset, cause } => {
                write!(
                    f,
                    "could not read the GTS v2 source at byte {offset} ({cause})"
                )
            }
            Self::Structure { offset, cause } => {
                write!(f, "no well-formed item at byte {offset} ({cause})")
            }
            Self::Opaque { offset, cause } => {
                write!(f, "the item at byte {offset} has no known kind ({cause})")
            }
            Self::Unsupported { offset, item } => {
                write!(
                    f,
                    "the walk does not read the {item:?} item at byte {offset}"
                )
            }
            Self::BeforeOpener { offset, item } => {
                write!(
                    f,
                    "a {item:?} item at byte {offset} precedes the first opener"
                )
            }
            Self::Opener { offset, cause } => {
                write!(f, "the opener at byte {offset} is malformed ({cause})")
            }
            Self::OpenerLinks {
                offset,
                hash_algorithm,
            } => write!(
                f,
                "the opener at byte {offset} names hash algorithm {hash_algorithm}, which this reader does not hold"
            ),
            Self::OpenerTooLong { offset, length } => write!(
                f,
                "the {length}-byte item at byte {offset} is too long to be an opener"
            ),
            Self::OpenerIdentifier { offset, .. } => write!(
                f,
                "the resync opener at byte {offset} stores an identifier other than its own"
            ),
            Self::ReadTooLarge { offset, length } => write!(
                f,
                "the {length}-byte read at byte {offset} is longer than this platform can address"
            ),
            Self::FieldTooLong {
                offset,
                field,
                length,
                limit,
            } => write!(
                f,
                "element {field} of the frame at byte {offset} is {length} bytes, over the {limit}-byte limit"
            ),
            Self::Frame {
                segment,
                offset,
                cause,
            } => write!(
                f,
                "the frame at byte {offset} of segment {segment} is malformed ({cause})"
            ),
            Self::UnknownFrameType {
                segment,
                offset,
                code,
            } => write!(
                f,
                "the frame at byte {offset} of segment {segment} has unknown type {code}"
            ),
            Self::Link {
                segment, offset, ..
            } => write!(
                f,
                "the stored identifier of the frame at byte {offset} of segment {segment} differs from its recomputed identifier"
            ),
            Self::PayloadLength {
                segment,
                offset,
                declared,
                stored,
            } => write!(
                f,
                "the frame at byte {offset} of segment {segment} declares {declared} payload bytes and stores {stored}"
            ),
            Self::Commit {
                segment,
                offset,
                claimed,
                observed,
                count_matches,
                root_matches,
            } => write!(
                f,
                "the commit at byte {offset} of segment {segment} claims {claimed} frames and {observed} were walked (count matches: {count_matches}, root matches: {root_matches})"
            ),
            Self::ItemLimit { limit } => {
                write!(f, "the input holds more than {limit} items")
            }
            Self::Reserve(cause) => write!(f, "could not reserve memory for the walk ({cause})"),
            Self::Range(cause) => cause.fmt(f),
        }
    }
}

purrdf_hash::error_sources!(
    WalkError,
    patterns
        Self::Source { cause, .. } => cause,
        Self::Structure { cause, .. } => cause,
        Self::Opaque { cause, .. } | Self::Opener { cause, .. } | Self::Frame { cause, .. } => cause,
        Self::Reserve(cause) => cause,
        Self::Range(cause) => cause,
);

const fn item_code(kind: ItemKind) -> &'static str {
    match kind {
        ItemKind::Header => "header",
        ItemKind::Frame => "frame",
        ItemKind::Offsets => "offsets",
        ItemKind::Locator => "locator",
        ItemKind::SnapshotLocator => "snapshot-locator",
        ItemKind::Resync => "resync",
        _ => "unknown",
    }
}

/// The numeric code of an item kind this reader does not name, so two unknown
/// kinds stay distinguishable. A named kind has no numeric field.
fn item_kind_value(kind: ItemKind) -> purrdf_hash::error::ErrorValue<'static> {
    match kind {
        ItemKind::Unknown(code) => purrdf_hash::error::ErrorValue::Unsigned(u128::from(code)),
        _ => purrdf_hash::error::ErrorValue::Absent,
    }
}

fn digest_value(digest: Option<&Digest>) -> purrdf_hash::error::ErrorValue<'_> {
    digest.map_or(purrdf_hash::error::ErrorValue::Absent, |digest| {
        purrdf_hash::error::ErrorValue::Bytes(digest)
    })
}

impl purrdf_hash::error::StructuredError for WalkError {
    purrdf_hash::error_visit! {
        Source { offset, cause } => "gts-v2-walk-source" {
            "offset" => ByteCount(u128::from(*offset)), "cause" => Cause(cause),
        },
        Structure { offset, cause } => "gts-v2-walk-structure" {
            "offset" => ByteCount(u128::from(*offset)), "cause" => Cause(cause),
        },
        Opaque { offset, cause } => "gts-v2-walk-opaque" {
            "offset" => ByteCount(u128::from(*offset)), "cause" => Cause(cause),
        },
        Unsupported { offset, item } => "gts-v2-walk-unsupported" {
            "offset" => ByteCount(u128::from(*offset)),
            "item" => Code(item_code(*item)),
            "kind" => Value(item_kind_value(*item)),
        },
        BeforeOpener { offset, item } => "gts-v2-walk-before-opener" {
            "offset" => ByteCount(u128::from(*offset)),
            "item" => Code(item_code(*item)),
            "kind" => Value(item_kind_value(*item)),
        },
        Opener { offset, cause } => "gts-v2-walk-opener" {
            "offset" => ByteCount(u128::from(*offset)), "cause" => Cause(cause),
        },
        OpenerLinks { offset, hash_algorithm } => "gts-v2-walk-opener-links" {
            "offset" => ByteCount(u128::from(*offset)),
            "hash_algorithm" => Unsigned(u128::from(hash_algorithm.get())),
        },
        OpenerTooLong { offset, length } => "gts-v2-walk-opener-too-long" {
            "offset" => ByteCount(u128::from(*offset)), "length" => ByteCount(u128::from(*length)),
        },
        OpenerIdentifier { offset, stored, computed } => "gts-v2-walk-opener-identifier" {
            "offset" => ByteCount(u128::from(*offset)),
            "stored" => Value(digest_value(stored.as_ref())),
            "computed" => Value(digest_value(Some(computed))),
        },
        ReadTooLarge { offset, length } => "gts-v2-walk-read-too-large" {
            "offset" => ByteCount(u128::from(*offset)), "length" => ByteCount(u128::from(*length)),
        },
        FieldTooLong { offset, field, length, limit } => "gts-v2-walk-field-too-long" {
            "offset" => ByteCount(u128::from(*offset)),
            "field" => Unsigned(u128::from(*field)),
            "length" => ByteCount(u128::from(*length)),
            "limit" => ByteCount(u128::from(*limit)),
        },
        Frame { segment, offset, cause } => "gts-v2-walk-frame" {
            "segment" => Unsigned(u128::from(*segment)),
            "offset" => ByteCount(u128::from(*offset)),
            "cause" => Cause(cause),
        },
        UnknownFrameType { segment, offset, code } => "gts-v2-walk-unknown-type" {
            "segment" => Unsigned(u128::from(*segment)),
            "offset" => ByteCount(u128::from(*offset)),
            "code" => Unsigned(u128::from(*code)),
        },
        Link { segment, offset, stored, computed } => "gts-v2-walk-link" {
            "segment" => Unsigned(u128::from(*segment)),
            "offset" => ByteCount(u128::from(*offset)),
            "stored" => Value(digest_value(stored.as_ref())),
            "computed" => Value(digest_value(computed.as_ref())),
        },
        PayloadLength { segment, offset, declared, stored } => "gts-v2-walk-payload-length" {
            "segment" => Unsigned(u128::from(*segment)),
            "offset" => ByteCount(u128::from(*offset)),
            "declared" => ByteCount(u128::from(*declared)),
            "stored" => ByteCount(u128::from(*stored)),
        },
        Commit { segment, offset, claimed, observed, count_matches, root_matches } => "gts-v2-walk-commit" {
            "segment" => Unsigned(u128::from(*segment)),
            "offset" => ByteCount(u128::from(*offset)),
            "claimed" => Unsigned(u128::from(*claimed)),
            "observed" => Unsigned(u128::from(*observed)),
            "count_matches" => Boolean(*count_matches),
            "root_matches" => Boolean(*root_matches),
        },
        ItemLimit { limit } => "gts-v2-walk-item-limit" {
            "limit" => Unsigned(u128::from(*limit)),
        },
        Reserve(cause) => "gts-v2-walk-reserve" { "cause" => Cause(cause) },
        Range(cause) => "gts-v2-walk-range" { "cause" => Cause(cause) },
    }
}

/// The open segment: what the walk has established since its opener.
struct Open {
    span: SegmentSpan,
    head: Digest,
    range: Range,
    frames: Vec<FrameSpan>,
}

impl Open {
    fn close(mut self, end: Option<u64>) -> (SegmentSpan, Vec<FrameSpan>) {
        self.span.end = end;
        (self.span, self.frames)
    }
}

struct Walker<'a, R> {
    source: &'a mut R,
    capacity: ReadCapacity,
    scratch: Vec<u8>,
}

/// Walk the segments and frames of a generation 2 file without reading any
/// payload byte.
///
/// `source` holds `length` bytes. `emit` receives each segment once, with its
/// frames in file order, when the segment ends: at the next opener or at the
/// end of the input. The segment open when a torn item stops the walk is also
/// emitted before the call returns [`WalkEnd::InsideItem`]: it ends at the
/// torn item when the bytes present name that item an opener, and has no end
/// otherwise.
///
/// Per frame the walk reads the frame's heads, content record, storage record,
/// identifier and signature list, and seeks over the payload. The bytes read
/// follow those fields and not the payload: content and signature fields are
/// limited to `capacity.payload.stored_bytes_per_frame`, every other field to
/// a few thousand bytes, and the buffer holds at most one frame without its
/// payload. The number of items is limited by `capacity.items`. The walk
/// issues small reads and many seeks; give it a source on which they are
/// cheap. A buffered reader discards its buffer on each seek and may read ahead
/// of the ranges the walk requests, so a caller that must keep payload bytes
/// out of underlying I/O passes an unbuffered source.
/// The capacities do not bound the work of scanning one item's structure
/// before its kind and field lengths are checked, so a caller that walks
/// untrusted input limits the input's length independently.
///
/// The caller keeps the first `length` bytes of `source` unchanged for the
/// entire call, including while `emit` runs. A change can make an emitted span
/// describe bytes that are no longer present, and the walk does not detect it.
///
/// An empty input holds no segments and ends complete.
///
/// # What the walk establishes
///
/// - The CBOR item boundaries of the whole input, each payload skipped by its
///   declared stored length.
/// - Each opener is a generation 2 header or resync opener whose hash
///   algorithm is available, and its identifier is recomputed from its bytes.
///   A resync opener's stored identifier equals that recomputed identifier.
/// - Each frame has a type known to the segment's registry and a well-formed
///   envelope: outer flags, identity fields, storage record and signature
///   list.
/// - The identifier stored after each payload equals the identifier
///   recomputed from the predecessor and the frame's head fields. The
///   identifier appears exactly where the payload's declared length places
///   it, because the walk follows that length to find it. For plain storage,
///   the stored length equals the declared decoded length.
/// - The chain of identifiers from the opener, so the order of the frames.
/// - For each commit frame, its count and root equal the count and root of the
///   identifiers walked, so the frames the commit covers.
///
/// # What the walk does not establish
///
/// - Payload bytes against the payload digest or the stored check. The
///   identifier covers the frame's head fields, not its storage record, stored
///   check or payload bytes. A payload replaced by other bytes of the same
///   length is not reported. A compressed payload replaced by bytes of any
///   length, with its byte-string head adjusted to match, is not reported
///   either, and neither is a storage record rewritten from plain to
///   compressed: the stored length is compared with the declared length only
///   for plain storage, so that comparison detects damage, not substitution.
/// - That a payload decompresses or decodes, or that content decodes against
///   the segment's term dictionary.
/// - Unit digests inside terms, row and blob frames.
/// - Signatures: the signature list is checked for grammar and order, and no
///   signature is verified.
/// - Parity, profile, canonical, sealing and lineage claims, and the offsets
///   and locator items that close an indexed segment: those items are
///   delimited and listed, not read.
/// - The end of a segment. The opener states no segment length and no field
///   authenticates one from the start, so a segment ends where the next
///   opener begins or where the input ends.
/// - For a resync opener, the place it declares and the digest of the earlier
///   bytes it carries.
/// - Frame types and item kinds that only a registry later than this reader's
///   defines. The walk refuses a segment that holds one with
///   [`WalkError::UnknownFrameType`] or [`WalkError::Unsupported`], where a
///   whole read skips a non-critical one: the walk cannot check the envelope
///   rules of a type it does not know.
///
/// Every [`SegmentSpan`] therefore carries [`Verification::StructureOnly`]. A
/// caller that needs payload integrity for a segment reads that segment fully
/// afterwards, for example with a [`Stream`](super::Stream).
///
/// # Errors
/// Returns [`WalkError`] for a source failure, a malformed item, a frame or
/// opener that violates the wire grammar, a resync opener whose stored
/// identifier is not its own, a frame whose identifier does not follow the
/// chain, a plain payload whose length differs from its declared length, a
/// commit whose count or root differs from the identifiers walked, an item the
/// walk does not read, a read longer than the platform can address, and a
/// capacity refusal. When the walk fails, `emit` has received every segment
/// that ended before the failing item and not the segment that holds it. A
/// truncated tail is not an error: it is reported as [`WalkEnd::InsideItem`].
pub fn walk_structure<R: Read + Seek>(
    source: &mut R,
    length: u64,
    capacity: ReadCapacity,
    mut emit: impl FnMut(&SegmentSpan, &[FrameSpan]),
) -> Result<WalkEnd, WalkError> {
    let mut walker = Walker {
        source,
        capacity,
        scratch: Vec::new(),
    };
    let mut current: Option<Open> = None;
    let mut segments = 0;
    let mut items = 0;
    let mut offset = 0;
    while offset < length {
        items += 1;
        if items > capacity.items {
            return Err(WalkError::ItemLimit {
                limit: capacity.items,
            });
        }
        let item = match StructuralRange::scan(
            walker.source,
            offset,
            length,
            Limits { max_depth: NESTING },
        ) {
            Ok(Some(item)) => item,
            Ok(None) => break,
            Err(cause) if cause.kind() == DecodeErrorKind::Truncated => {
                if let Some(open) = current.take() {
                    // A torn opener ends the segment before it. The bytes
                    // present may be too few to name the item; then the
                    // segment's end stays unknown.
                    let opener = walker.opens_segment(offset, length, open.span.registry)?;
                    let (span, frames) = open.close(opener.then_some(offset));
                    emit(&span, &frames);
                }
                return Ok(WalkEnd::InsideItem { offset, segments });
            }
            Err(cause) => {
                // A malformed item that opens a segment ends the segment before
                // it, as a torn opener does. Any other malformed item leaves
                // that segment's end unknown, so the segment is not emitted.
                if let Some(open) = current.take()
                    && walker.opens_segment(offset, length, open.span.registry)?
                {
                    let (span, frames) = open.close(Some(offset));
                    emit(&span, &frames);
                }
                return Err(WalkError::Structure { offset, cause });
            }
        };
        let registry = current
            .as_ref()
            .map_or(NonZeroU64::MAX, |open| open.span.registry);
        let (prefix, present) = walker.read_prefix(offset, item.encoded_len())?;
        let kind = Item::classify_prefix(&prefix[..present], registry).map_err(|reason| {
            WalkError::Opaque {
                offset,
                cause: WireError::new(reason, 0),
            }
        })?;
        match kind {
            ItemKind::Header | ItemKind::Resync => {
                if let Some(open) = current.take() {
                    let (span, frames) = open.close(Some(offset));
                    emit(&span, &frames);
                }
                current = Some(walker.open(item, segments, kind == ItemKind::Resync)?);
                segments += 1;
            }
            ItemKind::Frame => {
                let Some(open) = current.as_mut() else {
                    return Err(WalkError::BeforeOpener { offset, item: kind });
                };
                walker.frame(open, item)?;
            }
            ItemKind::Offsets | ItemKind::Locator | ItemKind::SnapshotLocator => {
                let Some(open) = current.as_mut() else {
                    return Err(WalkError::BeforeOpener { offset, item: kind });
                };
                open.span
                    .closing
                    .try_reserve(1)
                    .map_err(WalkError::Reserve)?;
                open.span.closing.push(ClosingSpan {
                    offset,
                    length: item.encoded_len(),
                    kind: match kind {
                        ItemKind::Offsets => ClosingKind::Offsets,
                        ItemKind::Locator => ClosingKind::Locator,
                        _ => ClosingKind::SnapshotLocator,
                    },
                });
            }
            _ => return Err(WalkError::Unsupported { offset, item: kind }),
        }
        offset = item.end();
    }
    if let Some(open) = current.take() {
        let (span, frames) = open.close(Some(length));
        emit(&span, &frames);
    }
    Ok(WalkEnd::Complete { segments })
}

impl<R: Read + Seek> Walker<'_, R> {
    fn read_at(&mut self, offset: u64, length: u64) -> Result<(), WalkError> {
        let too_large = || WalkError::ReadTooLarge { offset, length };
        let size = usize::try_from(length).map_err(|_| too_large())?;
        let start = self.scratch.len();
        let end = start.checked_add(size).ok_or_else(too_large)?;
        self.scratch.try_reserve(size).map_err(WalkError::Reserve)?;
        self.scratch.resize(end, 0);
        self.source
            .seek(SeekFrom::Start(offset))
            .and_then(|_| self.source.read_exact(&mut self.scratch[start..]))
            .map_err(|cause| WalkError::Source { offset, cause })
    }

    /// Read the array head and the kind head that open the `available` bytes at
    /// `offset`, and return them with the number read.
    ///
    /// Classification needs no byte past those two heads, so the walk never
    /// reads into the fields that follow the kind, the stored payload among
    /// them. Each head's length comes from its first byte.
    fn read_prefix(
        &mut self,
        offset: u64,
        available: u64,
    ) -> Result<([u8; PREFIX_LEN], usize), WalkError> {
        let mut prefix = [0; PREFIX_LEN];
        let mut present = 0;
        for _ in 0..2 {
            let remaining = available.saturating_sub(present as u64);
            if remaining == 0 {
                break;
            }
            let start = offset + present as u64;
            self.source
                .seek(SeekFrom::Start(start))
                .map_err(|cause| WalkError::Source {
                    offset: start,
                    cause,
                })?;
            let mut first = [0_u8; 1];
            self.source
                .read_exact(&mut first)
                .map_err(|cause| WalkError::Source {
                    offset: start,
                    cause,
                })?;
            prefix[present] = first[0];
            present += 1;
            let rest =
                wire_head_width(first[0]).min(usize::try_from(remaining).unwrap_or(usize::MAX)) - 1;
            self.source
                .read_exact(&mut prefix[present..present + rest])
                .map_err(|cause| WalkError::Source {
                    offset: start,
                    cause,
                })?;
            present += rest;
        }
        Ok((prefix, present))
    }

    /// Whether the item that starts at `offset` and has `length` bytes in the
    /// input names a segment opener under `registry`.
    fn opens_segment(
        &mut self,
        offset: u64,
        length: u64,
        registry: NonZeroU64,
    ) -> Result<bool, WalkError> {
        let (prefix, present) = self.read_prefix(offset, length - offset)?;
        Ok(matches!(
            Item::classify_prefix(&prefix[..present], registry),
            Ok(ItemKind::Header | ItemKind::Resync)
        ))
    }

    fn open(
        &mut self,
        item: StructuralRange,
        ordinal: u64,
        resync: bool,
    ) -> Result<Open, WalkError> {
        let offset = item.start();
        let length = item.encoded_len();
        if length > RESYNC_MAX_BYTES as u64 {
            return Err(WalkError::OpenerTooLong { offset, length });
        }
        self.scratch.clear();
        self.read_at(offset, length)?;
        let bytes = Item::first(&self.scratch)
            .map_err(|cause| WalkError::Structure { offset, cause })?
            .ok_or(WalkError::Opener {
                offset,
                cause: WireError::new(MalformedReason::WrongType, 0),
            })?;
        let opener_error = |cause| WalkError::Opener { offset, cause };
        let (header, stored) = if resync {
            let (header, stored) =
                Header::decode_resync_with_stored(bytes).map_err(opener_error)?;
            (header, Some(stored))
        } else {
            (Header::decode(bytes).map_err(opener_error)?, None)
        };
        let Some(identifier) = header.identifier() else {
            return Err(WalkError::OpenerLinks {
                offset,
                hash_algorithm: header.hash_algorithm(),
            });
        };
        if let Some(stored) = stored
            && stored != identifier.as_slice()
        {
            return Err(WalkError::OpenerIdentifier {
                offset,
                stored: stored.try_into().ok(),
                computed: identifier,
            });
        }
        Ok(Open {
            span: SegmentSpan {
                segment: ordinal,
                opener_offset: offset,
                opener_length: length,
                opener_identifier: identifier,
                resync,
                registry: header.registry_version(),
                end: None,
                sealed: false,
                covered: 0,
                closing: Vec::new(),
                verification: Verification::StructureOnly,
            },
            head: identifier,
            range: Range::new(&identifier),
            frames: Vec::new(),
        })
    }

    /// Locate the frame's elements, read everything but the payload body, and
    /// check the frame against the chain.
    #[allow(clippy::too_many_lines)] // One pass over the frame's elements in wire order.
    fn frame(&mut self, open: &mut Open, item: StructuralRange) -> Result<(), WalkError> {
        let segment = open.span.segment;
        let registry = open.span.registry;
        let offset = item.start();
        let stored_limit = self.capacity.payload.stored_bytes_per_frame;
        let mut children = item
            .array(self.source)
            .map_err(|cause| WalkError::Structure { offset, cause })?
            .ok_or(WalkError::Opaque {
                offset,
                cause: WireError::new(MalformedReason::WrongType, 0),
            })?;
        let mut elements = [(0, 0); FRAME_FIELDS];
        let mut count = 0;
        while let Some(child) = children
            .next(self.source)
            .map_err(|cause| WalkError::Structure { offset, cause })?
        {
            let slot = elements.get_mut(count).ok_or(WalkError::Opaque {
                offset,
                cause: WireError::new(MalformedReason::WrongLength, 0),
            })?;
            *slot = (child.start(), child.end());
            let size = child.encoded_len();
            // The payload body is skipped. The content record and the
            // signature list are bounded by the stored limit; every other
            // element is a small integer, flag, storage record or digest.
            let limit = if count == FrameField::Payload as usize {
                u64::MAX
            } else if count == FrameField::Content as usize
                || count == FrameField::Signatures as usize
            {
                stored_limit
            } else {
                RESYNC_MAX_BYTES as u64
            };
            if size > limit {
                return Err(WalkError::FieldTooLong {
                    offset,
                    field: count as u8,
                    length: size,
                    limit,
                });
            }
            count += 1;
        }
        if count != FRAME_FIELDS {
            return Err(WalkError::Opaque {
                offset,
                cause: WireError::new(MalformedReason::WrongLength, 0),
            });
        }
        let storage = elements[FrameField::Storage as usize];
        let payload = elements[FrameField::Payload as usize];
        let identifier = elements[FrameField::Identifier as usize];

        // The payload's head gives the stored length. The first byte gives the
        // head's extent, and only that extent is read: no body byte is read.
        self.scratch.clear();
        self.read_at(payload.0, 1)?;
        let extent = wire_head_width(self.scratch[0]) as u64;
        self.scratch.clear();
        self.read_at(payload.0, extent.min(payload.1 - payload.0))?;
        let mut cursor = self.scratch.as_slice();
        let stored = head::read_argument(&mut cursor, head::BYTES).ok_or(WalkError::Frame {
            segment,
            offset,
            cause: WireError::new(MalformedReason::WrongType, 0),
        })?;
        let width = (self.scratch.len() - cursor.len()) as u64;
        // The head was read again from the source: its value is checked
        // against the element's extent without trusting it in arithmetic.
        let payload_offset = payload.0 + width;
        if head::head_len(stored) as u64 != width
            || payload_offset.checked_add(stored) != Some(payload.1)
        {
            return Err(WalkError::Frame {
                segment,
                offset,
                cause: WireError::new(MalformedReason::NotDeterministic, 0),
            });
        }

        // The head region through the storage record, then the identifier and
        // the signature list: the frame without its payload.
        self.scratch.clear();
        self.read_at(offset, storage.1 - offset)?;
        self.read_at(payload.1, item.end() - payload.1)?;
        let within = |at: u64| {
            usize::try_from(at - offset).map_err(|_| WalkError::ReadTooLarge {
                offset,
                length: at - offset,
            })
        };
        let mut ends = [0usize; FRAME_FIELDS];
        for (end, element) in ends
            .iter_mut()
            .zip(&elements)
            .take(FrameField::Storage as usize + 1)
        {
            *end = within(element.1)?;
        }
        let after_storage = ends[FrameField::Storage as usize];
        ends[FrameField::Payload as usize] = after_storage;
        ends[FrameField::Identifier as usize] = within(storage.1 + (identifier.1 - identifier.0))?;
        ends[FrameField::Signatures as usize] = self.scratch.len();
        let envelope = FrameEnvelope::new(&self.scratch, ends);

        let code = envelope
            .read_field(FrameField::FrameType)
            .uint()
            .map_err(|cause| WalkError::Frame {
                segment,
                offset,
                cause,
            })?;
        let Some(kind) = FrameType::from_registry(code, registry) else {
            return Err(WalkError::UnknownFrameType {
                segment,
                offset,
                code,
            });
        };
        let frame_error = |cause| WalkError::Frame {
            segment,
            offset,
            cause,
        };
        envelope.check_range_head(registry).map_err(frame_error)?;
        envelope.check_signatures(registry).map_err(frame_error)?;
        let link = envelope.check_link(&open.head, None, registry);
        if let Some(cause) = link.identifier_error.or(link.identity_error) {
            return Err(frame_error(cause));
        }
        if link.state != LinkState::Linked {
            return Err(WalkError::Link {
                segment,
                offset,
                stored: link.stored_identifier,
                computed: link.computed_identifier,
            });
        }
        if envelope.field(FrameField::Storage) == [0x81, 1] {
            let declared = envelope
                .read_field(FrameField::DecodedLength)
                .uint()
                .map_err(frame_error)?;
            if declared != stored {
                return Err(WalkError::PayloadLength {
                    segment,
                    offset,
                    declared,
                    stored,
                });
            }
        }

        let mut covers = None;
        if kind == FrameType::Commit {
            let claim = envelope.commit_claim_content().map_err(frame_error)?;
            let check: CommitCheck = open.range.check_commit(claim, link.state);
            if !check.valid {
                return Err(WalkError::Commit {
                    segment,
                    offset,
                    claimed: claim.count,
                    observed: check.actual_count,
                    count_matches: check.count_matches,
                    root_matches: check.root_matches,
                });
            }
            covers = Some(check.actual_count);
            open.span.sealed = true;
            open.span.covered = check.actual_count;
        }
        let class = link.frame_class(envelope.transparent(), Some(code), registry);
        if let Some(identifier) = link.effective_identifier {
            open.range.append(&identifier).map_err(WalkError::Range)?;
            open.head = identifier;
        }
        if class == FrameClass::Counted && kind != FrameType::Commit {
            open.span.sealed = false;
        }
        open.frames.try_reserve(1).map_err(WalkError::Reserve)?;
        open.frames.push(FrameSpan {
            offset,
            length: item.encoded_len(),
            frame_type: kind,
            payload_offset,
            payload_length: stored,
            covers,
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::{ReadCapacity, Walker};

    /// The prefix read at `offset` for an item of `available` bytes.
    fn prefix_of(bytes: &[u8], offset: u64, available: u64) -> Vec<u8> {
        let mut source = Cursor::new(bytes);
        let mut walker = Walker {
            source: &mut source,
            capacity: ReadCapacity::default(),
            scratch: Vec::new(),
        };
        let (prefix, present) = walker
            .read_prefix(offset, available)
            .expect("the bytes are present");
        prefix[..present].to_vec()
    }

    #[test]
    fn a_prefix_stops_after_the_kind_head() {
        // A frame array of 11 fields and kind 8, then a byte string header
        // that starts the stored payload. The read returns the two heads only.
        let bytes = [0x8b, 0x08, 0x58, 0x20, 0xab, 0xab];
        assert_eq!(prefix_of(&bytes, 0, bytes.len() as u64), [0x8b, 0x08]);
    }

    #[test]
    fn a_wide_kind_head_is_read_in_full() {
        // A kind of 300 needs a three-byte head after the one-byte array head.
        let bytes = [0x8b, 0x19, 0x01, 0x2c, 0xee];
        assert_eq!(
            prefix_of(&bytes, 0, bytes.len() as u64),
            [0x8b, 0x19, 0x01, 0x2c]
        );
    }

    #[test]
    fn a_prefix_is_bounded_by_the_item_extent() {
        // The item ends after its array head, so the kind head is not read.
        let bytes = [0x8b, 0x08, 0xff];
        assert_eq!(prefix_of(&bytes, 0, 1), [0x8b]);
    }
}
