// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use core::{fmt, num::NonZeroU64, ops::Range};
use std::{borrow::Cow, collections::TryReserveError, io};

use purrdf_lex::cbor::StructuralError;

use super::ObjectRead;
use crate::v2::fields::Fields;
use crate::v2::{
    FrameEnvelope, FrameField, Item, PayloadBudget, PayloadCapacity, PayloadCheck, PayloadDamage,
    PayloadRefusal, PayloadResourceError, PayloadState, StoredState, WireError,
};

pub(in crate::v2) const REGISTRY: NonZeroU64 =
    NonZeroU64::new(3).expect("registry three is nonzero");
pub(in crate::v2) const TYPE: u8 = crate::v2::FrameType::Snapshot as u8;
pub(in crate::v2) const HEADER: [u8; 11] = [0x87, 1, 2, 3, 1, 0x81, 1, 0x81, 1, 0x81, 1];

/// The role authenticated inside a snapshot frame's decoded payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum SnapshotRole {
    /// A catalog bootstrap committed by a following P5 frame.
    Root = 1,
    /// A layout manifest, directory or data page.
    Block = 2,
    /// A P6 authority statement.
    Authority = 3,
}

/// The immutable local occurrence of a child named by a parent frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SnapshotLocation {
    /// P1 digest of the decoded role and body.
    pub digest: [u8; 32],
    /// Byte offset from the start of this representation.
    pub start: u64,
    /// Length of the complete encoded frame.
    pub encoded: u64,
    /// Length of its decoded payload.
    pub decoded: u64,
}

impl purrdf_hash::error::StructuredError for SnapshotLocation {
    purrdf_hash::error_visit! {
        @record self { digest, start, encoded, decoded } => "gts-snapshot-location" {
            "digest" => Bytes(&self.digest),
            "start" => Unsigned(u128::from(self.start)),
            "encoded" => ByteCount(u128::from(self.encoded)),
            "decoded" => ByteCount(u128::from(self.decoded))
        }
    }
}

impl SnapshotLocation {
    /// Resolve a backward address before issuing its physical read.
    ///
    /// # Errors
    /// Rejects zero-length, overlapping or out-of-representation frames.
    pub fn from_parent(
        parent: u64,
        digest: [u8; 32],
        back: u64,
        encoded: u64,
        decoded: u64,
    ) -> Result<Self, SnapshotError> {
        if encoded == 0 || encoded > back {
            return Err(SnapshotError::Extent);
        }
        Ok(Self {
            digest,
            start: parent.checked_sub(back).ok_or(SnapshotError::Extent)?,
            encoded,
            decoded,
        })
    }

    pub(super) fn parse(fields: &mut Fields<'_>, parent: u64) -> Result<Self, SnapshotError> {
        fields.record(4)?;
        Self::from_parent(
            parent,
            *fields.fixed_bytes()?,
            fields.uint()?,
            fields.uint()?,
            fields.uint()?,
        )
    }
}

/// A role-2 frame that the native reader authenticated at this exact occurrence.
/// A transport can retain this receipt only alongside the original immutable bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VerifiedBlockLocation(SnapshotLocation);

impl VerifiedBlockLocation {
    /// Encoded extent, decoded size and payload digest verified by the reader.
    #[must_use]
    pub const fn location(self) -> SnapshotLocation {
        self.0
    }
}

/// Limits shared by one physical snapshot session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnapshotBounds {
    /// Maximum newly fetched role-2 catalog, manifest and child blocks.
    pub blocks: u64,
    /// Maximum physical range calls.
    pub requests: u64,
    /// Maximum requested bytes, including incomplete responses.
    pub physical: u64,
    /// Maximum length of one physical range.
    pub per_request: u64,
    /// Maximum logical bytes returned from one snapshot range, across all physical units.
    pub range_output: u64,
    /// Maximum cumulative declared decoded lengths.
    pub decoded: u64,
    /// Maximum encoded length of a checked bootstrap, located native, or enclosing P4 frame.
    pub per_encoded_frame: u64,
    /// Maximum declared decoded length per visited frame.
    pub per_frame: u64,
}

/// Counters for actual requested ranges and admitted decode work.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SnapshotTraffic {
    /// Admitted role-2 fetches, including attempts returning a withheld range.
    pub blocks: u64,
    /// Number of physical callbacks invoked.
    pub requests: u64,
    /// Total requested bytes, including unavailable responses.
    pub physical: u64,
    /// Total decoded lengths admitted.
    pub decoded: u64,
    /// Native frames whose role and parent pin verified.
    pub verified_frames: u64,
}

/// Failure to obtain bounded, verified snapshot data.
#[derive(Debug)]
#[non_exhaustive]
pub enum SnapshotError {
    /// This immutable extent lacks a snapshot locator.
    NotPublished,
    /// The manifest declares a layout revision the reader does not implement.
    UnsupportedLayout(u64),
    /// Unknown descriptor requirement prevents deciding which projections are mandatory.
    UnsupportedRequirement(u64),
    /// Required descriptor discovery cannot establish the selected claim.
    DescriptorUnsupported {
        /// First unsupported claim.
        finding: super::DescriptorFinding,
        /// Unavailable blocks encountered during discovery.
        missing: Vec<super::native::MissingSnapshotBlock>,
    },
    /// The descriptor catalog contradicts its routing, coverage or manifest.
    Catalog(super::CatalogProblem),
    /// A descriptor page or payload was withheld at this location.
    DescriptorWithheld(SnapshotLocation),
    /// The caller's limits prevent certification or use of this descriptor block.
    DescriptorCapacity(SnapshotLocation),
    /// A range is outside its object, overlaps a parent or exceeds a wire bound.
    Extent,
    /// Caller resource limits refused the next range or decode.
    Capacity,
    /// The driving VALUES table exceeds the row budget.
    ValuesLimit {
        /// Number of supplied rows including duplicates.
        attempted: usize,
        /// Maximum number of rows.
        limit: usize,
    },
    /// The physical transcript cannot retain the next range.
    TranscriptLimit {
        /// Number of records including the next read.
        attempted: u64,
        /// Maximum number of recorded ranges.
        limit: u64,
    },
    /// The holder withheld the range.
    Withheld,
    /// The HTTP server declined an exact partial response.
    HttpStatus(u16),
    /// The response fields do not identify one exact, unencoded byte range.
    HttpHeaders,
    /// The holder returned a different number of bytes than requested.
    ResponseLength {
        /// Number of bytes requested.
        expected: usize,
        /// Number returned by the callback.
        received: usize,
    },
    /// Storage, role-bound digest, link, commit or caller pin disagrees.
    Identity,
    /// A frame, catalog or typed layout violates its required shape.
    Structure,
    /// The recovered manifest disagrees with the selected binding.
    Selector,
    /// A delegated authority block failed its independent verification.
    Authority(super::AuthorityRejection),
    /// Private pages or catalogs require a reader that supports sealed child references.
    UnsupportedPrivateLayout,
    /// The expected private block and the reason verification could not finish.
    PrivateBlock {
        /// Expected setup identifier or inner payload location.
        location: SnapshotLocation,
        /// Underlying read or validation failure.
        cause: Box<Self>,
    },
    /// Frame emission or signing failed.
    Write(crate::v2::SegmentWriteError),
    /// P4 declaration or pack member content could not be decoded.
    TransportContent(Box<crate::v2::ReadFailure>),
    /// The caller supplied no location for an external declaration.
    NoLocation,
    /// No eligible unit of a recipe was located in its declaring segment.
    MissingUnit,
    /// The transport could not read the occurrence.
    Io(io::Error),
    /// Wire grammar failed at a known byte.
    Wire(WireError),
    /// The CBOR sequence could not be structurally framed.
    Framing(StructuralError),
    /// The checked payload could not be materialized.
    Resource(PayloadResourceError),
    /// Host allocation refused an admitted resident buffer.
    Allocation(TryReserveError),
    /// Bounded storage for native rows or retained ranges failed.
    Storage(purrdf_lex::allocation::StorageError),
    /// P1 refused this storage representation.
    PayloadRefused(PayloadRefusal),
    /// P1 found damage in the returned payload.
    Damaged(PayloadDamage),
}

impl fmt::Display for SnapshotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Storage(e) => e.fmt(f),
            Self::NotPublished => f.write_str("the object does not end in a snapshot publication"),
            Self::UnsupportedLayout(revision) => {
                write!(f, "unsupported snapshot layout revision {revision}")
            }
            Self::UnsupportedRequirement(code) => {
                write!(f, "unknown descriptor requirement {code}")
            }
            Self::Catalog(problem) => write!(
                f,
                "snapshot descriptor catalog failed the {problem:?} check"
            ),
            Self::DescriptorUnsupported { finding, .. } => {
                write!(f, "required descriptor unavailable ({})", finding.code())
            }
            Self::DescriptorWithheld(loc) => {
                write!(f, "descriptor block withheld at byte {}", loc.start)
            }
            Self::DescriptorCapacity(loc) => write!(
                f,
                "insufficient capacity for the descriptor block at byte {}",
                loc.start
            ),
            Self::Extent => f.write_str("snapshot frame extent is invalid"),
            Self::Capacity => f.write_str("snapshot operation exceeded the caller's capacity"),
            Self::ValuesLimit { attempted, limit } => {
                write!(f, "snapshot VALUES needs {attempted} rows, limit {limit}")
            }
            Self::TranscriptLimit { attempted, limit } => write!(
                f,
                "snapshot transcript needs {attempted} ranges, limit {limit}"
            ),
            Self::Withheld => f.write_str("the requested snapshot range was withheld"),
            Self::HttpStatus(status) => write!(
                f,
                "expected HTTP 206 for a snapshot range, received {status}"
            ),
            Self::HttpHeaders => f.write_str(
                "expected an unencoded snapshot range with exact Content-Range and Content-Length",
            ),
            Self::ResponseLength { expected, received } => {
                write!(f, "expected {expected} snapshot bytes, received {received}")
            }
            Self::Identity => f.write_str("snapshot identity check failed"),
            Self::Structure => f.write_str("invalid snapshot structure"),
            Self::Selector => f.write_str("snapshot binding differs from its selector"),
            Self::Authority(_) => f.write_str("the snapshot authority record was rejected"),
            Self::UnsupportedPrivateLayout => {
                f.write_str("private snapshot requires paged layout support")
            }
            Self::PrivateBlock { cause, .. } => cause.fmt(f),
            Self::Write(e) => e.fmt(f),
            Self::TransportContent(e) => e.fmt(f),
            Self::NoLocation => f.write_str("no authorized location for external snapshot object"),
            Self::MissingUnit => f.write_str("missing eligible snapshot recipe unit"),
            Self::Io(e) => e.fmt(f),
            Self::Wire(e) => e.fmt(f),
            Self::Framing(e) => e.fmt(f),
            Self::Resource(e) => e.fmt(f),
            Self::Allocation(e) => e.fmt(f),
            Self::PayloadRefused(e) => write!(f, "snapshot payload refused ({e:?})"),
            Self::Damaged(e) => write!(f, "snapshot payload damaged ({e:?})"),
        }
    }
}
purrdf_lex::error_source!(SnapshotError => {
    Self::Write(e) => e,
    Self::Storage(e) => e,
    Self::TransportContent(e) => e.as_ref(),
    Self::Authority(super::AuthorityRejection::Framing(e)) => e,
    Self::Authority(super::AuthorityRejection::Wire(e)) => e,
    Self::PrivateBlock { cause, .. } => cause.as_ref(),
    Self::Damaged(PayloadDamage::DecodeFailed(e)) => e,
    Self::Io(e) => e,
    Self::Wire(e) => e,
    Self::Framing(e) => e,
    Self::Resource(e) => e,
    Self::Allocation(e) => e,
});

impl purrdf_hash::error::StructuredError for SnapshotError {
    purrdf_hash::error_visit! {
        Storage(e) => "gts-snapshot-storage" { "cause" => Cause(e) },
        NotPublished => "gts-snapshot-not-published" {},
        UnsupportedLayout(revision) => "gts-snapshot-unsupported-layout" { "revision" => Unsigned(u128::from(*revision)) },
        UnsupportedRequirement(code) => "gts-snapshot-requirement" { "code" => Unsigned(u128::from(*code)) },
        Catalog(problem) => "gts-snapshot-catalog" { "problem" => Record(problem) },
        DescriptorUnsupported { finding, missing } => "gts-descriptor-unsupported" {
            "finding" => Code(finding.code()),
            "missing" => List(missing.iter().map(|m| purrdf_hash::error::ErrorValue::Record(m)))
        },
        DescriptorWithheld(block) => "gts-descriptor-withheld" { "block" => Record(block) },
        DescriptorCapacity(block) => "gts-descriptor-capacity" { "block" => Record(block) },
        Extent => "gts-snapshot-extent" {},
        Capacity => "gts-snapshot-capacity" {},
        ValuesLimit {attempted,limit} => "gts-snapshot-values-limit" {
            "attempted"=>Unsigned(*attempted as u128), "limit"=>Unsigned(*limit as u128)
        },
        TranscriptLimit {attempted,limit} => "gts-snapshot-transcript-limit" {
            "attempted"=>Unsigned(u128::from(*attempted)), "limit"=>Unsigned(u128::from(*limit))
        },
        Withheld => "gts-snapshot-withheld" {},
        HttpStatus(status) => "gts-snapshot-http-status" { "status" => Unsigned(u128::from(*status)) },
        HttpHeaders => "gts-snapshot-http-headers" {},
        ResponseLength { expected, received } => "gts-snapshot-response-length" {
            "expected" => ByteCount(*expected as u128), "received" => ByteCount(*received as u128),
        },
        Identity => "gts-snapshot-identity" {},
        Structure => "gts-snapshot-structure" {},
        Selector => "gts-snapshot-selector" {},
        Authority(cause) => "gts-snapshot-authority" { "rejection" => Record(cause) },
        UnsupportedPrivateLayout => "gts-private-layout-unsupported" {},
        PrivateBlock { location, cause } => "gts-private-snapshot-block" {
            "block" => Record(location), "cause" => Cause(cause.as_ref()),
        },
        Write(cause) => "gts-snapshot-write" { "cause" => Cause(cause) },
        TransportContent(cause) => "gts-snapshot-transport-content" { "cause" => Cause(cause.as_ref()) },
        NoLocation => "gts-snapshot-no-location" {},
        MissingUnit => "gts-snapshot-missing-unit" {},
        Io(cause) => "gts-snapshot-io" { "cause" => Cause(cause) },
        Wire(cause) => "gts-snapshot-wire" { "cause" => Cause(cause) },
        Framing(cause) => "gts-snapshot-framing" { "cause" => Cause(cause) },
        Resource(cause) => "gts-snapshot-resource" { "cause" => Cause(cause) },
        Allocation(cause) => "gts-snapshot-allocation" { "cause" => Cause(cause) },
        PayloadRefused(cause) => "gts-snapshot-payload-refused" { "cause" => Cause(cause) },
        Damaged(cause) => "gts-snapshot-damage" { "cause" => Cause(cause) },
    }
}
purrdf_lex::variant_from!(SnapshotError { Write(crate::v2::SegmentWriteError), Io(io::Error), Wire(WireError), Framing(StructuralError), Resource(PayloadResourceError), Allocation(TryReserveError) });

/// An exact encoded native frame and its verified decoded payload.
///
/// Plain bodies borrow the resident frame when accessed.
#[derive(Debug)]
pub struct SnapshotBlock {
    encoded: Vec<u8>,
    payload: BlockPayload,
}

#[derive(Debug)]
enum BlockPayload {
    Stored(Range<usize>),
    Decompressed(Vec<u8>),
    Private(crate::v2::read::Plaintext),
}

impl SnapshotBlock {
    pub(super) const fn is_private(&self) -> bool {
        matches!(self.payload, BlockPayload::Private(_))
    }

    pub(super) const fn private(encoded: Vec<u8>, inner: crate::v2::read::Plaintext) -> Self {
        Self {
            encoded,
            payload: BlockPayload::Private(inner),
        }
    }

    /// Exact envelope bytes, including P6 signature entries.
    #[must_use]
    pub fn encoded(&self) -> &[u8] {
        &self.encoded
    }
    /// Complete decoded metadata or page including its role.
    #[must_use]
    pub fn payload(&self) -> &[u8] {
        match &self.payload {
            BlockPayload::Stored(range) => &self.encoded[range.clone()],
            BlockPayload::Decompressed(bytes) => bytes,
            BlockPayload::Private(bytes) => bytes.as_slice(),
        }
    }
    /// One deterministic CBOR value following the authenticated role tag.
    #[must_use]
    pub fn body(&self) -> &[u8] {
        // A checked native payload starts with a two-item array and a one-byte role.
        &self.payload()[2..]
    }
}

/// One requested range of an immutable snapshot publication.
/// A served range can still fail authentication.
#[derive(Debug)]
pub struct SnapshotRead {
    /// Zero-based compound consultation.
    pub consultation: usize,
    /// Set or member publication selected for this request.
    pub publication: [u8; 32],
    /// Byte start within this immutable representation.
    pub start: u64,
    /// Number of bytes requested.
    pub length: u64,
    /// Physical P4 callbacks in issue order. Direct reads use this range itself.
    pub objects: Vec<ObjectRead>,
    /// Number of physical reads charged, zero on a cache hit.
    pub requests: u64,
    /// The reader received exactly the requested bytes.
    pub served: bool,
    /// Parent pin and decoded extent, absent for bootstrap reads.
    pub expected: Option<SnapshotLocation>,
    /// The expected frame passed role, digest and length verification.
    pub verified: bool,
}

impl purrdf_hash::error::StructuredError for SnapshotRead {
    purrdf_hash::error_visit! {
        @record self {consultation, publication, start, length, objects, requests, served, expected, verified} => "gts-snapshot-read" {
            "consultation" => Unsigned(self.consultation as u128),
            "publication" => Bytes(&self.publication),
            "start" => Unsigned(u128::from(self.start)),
            "length" => ByteCount(u128::from(self.length)),
            "objects" => List(self.objects.iter().map(|r|purrdf_hash::error::ErrorValue::Record(r))),
            "requests" => Unsigned(u128::from(self.requests)),
            "served" => Boolean(self.served),
            "expected" => Value(self.expected.as_ref().map_or(purrdf_hash::error::ErrorValue::Absent, |pin| purrdf_hash::error::ErrorValue::Record(pin))),
            "verified" => Boolean(self.verified)
        }
    }
}

#[derive(Debug)]
pub(super) struct Transcript {
    pub(super) consultation: usize,
    pub(super) publication: [u8; 32],
    pub(super) reads: Vec<SnapshotRead>,
    pub(super) max_ranges: u64,
}

/// A caller-owned, synchronous range reader for one immutable object.
#[derive(Debug)]
pub struct SnapshotReader<R> {
    pub(super) reader: R,
    pub(super) size: u64,
    pub(super) limits: SnapshotBounds,
    pub(super) usage: SnapshotTraffic,
    pub(super) transcript: Option<Transcript>,
}

impl<R: SnapshotRangeInput> SnapshotReader<R> {
    /// Bind a checked object extent to an exact range transport and capacities.
    pub const fn new(size: u64, limits: SnapshotBounds, read: R) -> Self {
        Self {
            reader: read,
            size,
            limits,
            transcript: None,
            usage: SnapshotTraffic {
                blocks: 0,
                requests: 0,
                physical: 0,
                decoded: 0,
                verified_frames: 0,
            },
        }
    }

    // Keep the running transcript in request order as the active transport
    // switches between member and set, including nested rank translations.
    pub(super) fn continue_from<T>(&mut self, previous: &mut SnapshotReader<T>) {
        self.usage = previous.usage;
        if let (Some(current), Some(prior)) = (&mut self.transcript, &mut previous.transcript) {
            core::mem::swap(&mut current.reads, &mut prior.reads);
        }
    }

    /// Return the work attempted through this reader.
    #[must_use]
    pub const fn traffic(&self) -> SnapshotTraffic {
        self.usage
    }

    pub(super) fn admit_decode(&mut self, length: u64) -> Result<(), SnapshotError> {
        self.usage.admit(self.limits, length)
    }

    pub(super) fn fetch(&mut self, start: u64, length: u64) -> Result<Vec<u8>, SnapshotError> {
        self.fetch_range(start, length, None)
    }

    fn fetch_range(
        &mut self,
        start: u64,
        length: u64,
        expected: Option<SnapshotLocation>,
    ) -> Result<Vec<u8>, SnapshotError> {
        start
            .checked_add(length)
            .filter(|&v| v <= self.size)
            .ok_or(SnapshotError::Extent)?;
        if length > self.limits.range_output {
            return Err(SnapshotError::Capacity);
        }
        let preceding = self.usage.requests;
        if let Some(trace) = &mut self.transcript {
            if trace.reads.len() as u64 >= trace.max_ranges {
                return Err(SnapshotError::TranscriptLimit {
                    attempted: trace.reads.len() as u64 + 1,
                    limit: trace.max_ranges,
                });
            }
            trace.reads.try_reserve(1)?;
        }
        let mut objects = Vec::new();
        let response = self.reader.range_recorded(
            start,
            length,
            self.limits,
            &mut self.usage,
            self.transcript.as_ref().map(|_| &mut objects),
        );
        if let Some(trace) = &mut self.transcript {
            trace.reads.push(SnapshotRead {
                consultation: trace.consultation,
                objects,
                publication: trace.publication,
                start,
                length,
                expected,
                requests: self.usage.requests.saturating_sub(preceding),
                served: response
                    .as_ref()
                    .is_ok_and(|bytes| bytes.len() as u64 == length),
                verified: false,
            });
        }
        let bytes = response?;
        if bytes.len() as u64 != length {
            return Err(SnapshotError::ResponseLength {
                expected: usize::try_from(length).map_err(|_| SnapshotError::Capacity)?,
                received: bytes.len(),
            });
        }
        Ok(bytes)
    }

    /// Read and verify an entire native frame under its parent's location.
    ///
    /// # Errors
    /// Returns the failed physical, admission, identity or role check before exposing bytes.
    pub fn read_block(
        &mut self,
        location: SnapshotLocation,
        role: SnapshotRole,
    ) -> Result<SnapshotBlock, SnapshotError> {
        if location.encoded == 0 {
            return Err(SnapshotError::Extent);
        }
        let new_block = role == SnapshotRole::Block
            && self
                .reader
                .verified_block(location)
                .is_none_or(|pin| pin.location() != location);
        if location.encoded > self.limits.per_encoded_frame
            || (new_block && self.usage.blocks >= self.limits.blocks)
        {
            return Err(SnapshotError::Capacity);
        }
        let preceding = self.usage;
        self.admit_decode(location.decoded)?;
        if new_block {
            self.usage.blocks += 1;
        }
        let encoded = self.fetch_range(location.start, location.encoded, Some(location));
        if encoded.is_err() && self.usage.requests == preceding.requests {
            self.usage = preceding;
        }
        let encoded = encoded?;
        let frame = exact_frame(&encoded)?;
        if frame.read_field(FrameField::DecodedLength).uint()? != location.decoded
            || frame.read_field(FrameField::PayloadDigest).fixed_bytes()? != &location.digest
        {
            return Err(SnapshotError::Identity);
        }
        let decoded = checked_native(&frame, role, location.encoded, location.decoded)?;
        let payload = match decoded {
            Cow::Borrowed(bytes) => {
                let end = frame.start(FrameField::Identifier);
                BlockPayload::Stored(end - bytes.len()..end)
            }
            Cow::Owned(bytes) => BlockPayload::Decompressed(bytes),
        };
        if new_block {
            self.reader
                .retain_verified_block(VerifiedBlockLocation(location));
        }
        if let Some(trace) = &mut self.transcript {
            trace
                .reads
                .last_mut()
                .ok_or(SnapshotError::Structure)?
                .verified = true;
        }
        self.usage.verified_frames += 1;
        Ok(SnapshotBlock { encoded, payload })
    }
}

pub(super) fn exact_frame(bytes: &[u8]) -> Result<FrameEnvelope<'_>, SnapshotError> {
    Item::first(bytes)?
        .filter(|item| item.bytes().len() == bytes.len())
        .ok_or(SnapshotError::Structure)?
        .frame()?
        .ok_or(SnapshotError::Structure)
}

pub(super) fn checked_native<'a>(
    frame: &FrameEnvelope<'a>,
    role: SnapshotRole,
    encoded: u64,
    decoded: u64,
) -> Result<Cow<'a, [u8]>, SnapshotError> {
    if frame.field(FrameField::FrameType) != [TYPE]
        || frame.field(FrameField::Critical) != [0xf4]
        || frame.field(FrameField::Transparent) != [0xf4]
        || frame.field(FrameField::Content) != [0x80]
    {
        return Err(SnapshotError::Structure);
    }
    frame
        .read_field(FrameField::Identifier)
        .fixed_bytes::<32>()?;
    frame.check_signatures(REGISTRY)?;
    let mut budget = PayloadBudget::new(PayloadCapacity {
        stored_bytes_per_frame: encoded,
        decoded_bytes_per_frame: decoded,
        decoded_bytes_per_read: decoded,
    });
    let wire = frame.payload_wire(REGISTRY);
    let PayloadCheck {
        stored,
        state,
        malformed,
        ..
    } = frame.check_payload(wire, &mut budget)?;
    if let Some(error) = malformed {
        return Err(error.into());
    }
    if stored == Some(StoredState::Mismatch) {
        return Err(SnapshotError::Identity);
    }
    let payload = match state {
        PayloadState::Verified(p) => p,
        PayloadState::Unchecked(reason) => return Err(SnapshotError::PayloadRefused(reason)),
        PayloadState::Damaged(reason) => return Err(SnapshotError::Damaged(reason)),
    };
    if frame_role(frame, &payload, wire.compressed_length().is_some())? != role {
        return Err(SnapshotError::Structure);
    }
    Ok(payload)
}

/// Common role and deterministic body grammar for sparse and sequential readers.
pub(in crate::v2) fn frame_role(
    frame: &FrameEnvelope<'_>,
    payload: &[u8],
    compressed: bool,
) -> Result<SnapshotRole, WireError> {
    payload_role(payload).map_err(|error| {
        let start = frame.start(FrameField::Payload);
        let offset = if compressed {
            start
        } else {
            start
                .saturating_add(purrdf_lex::cbor::head::head_len(payload.len() as u64))
                .saturating_add(error.offset)
        };
        WireError::new(error.reason, offset)
    })
}

pub(in crate::v2) fn payload_role(payload: &[u8]) -> Result<SnapshotRole, WireError> {
    let mut fields = Fields::new(payload);
    fields.record(2)?;
    let offset = fields.offset();
    let role = match fields.uint()? {
        1 => SnapshotRole::Root,
        2 => SnapshotRole::Block,
        3 => SnapshotRole::Authority,
        _ => {
            return Err(WireError::new(
                crate::v2::MalformedReason::UnregisteredValue,
                offset,
            ));
        }
    };
    fields.closed_value()?;
    fields.finish()?;
    Ok(role)
}
impl SnapshotTraffic {
    pub(super) fn admit(
        &mut self,
        limits: SnapshotBounds,
        length: u64,
    ) -> Result<(), SnapshotError> {
        self.decoded = self
            .decoded
            .checked_add(length)
            .filter(|&n| n <= limits.decoded && length <= limits.per_frame)
            .ok_or(SnapshotError::Capacity)?;
        Ok(())
    }
}

/// A direct byte-range callback or a resolver for an explicitly declared P4 object.
pub trait SnapshotRangeInput {
    /// Return the verified role-2 receipt for bytes still held at this exact
    /// location in this immutable representation. A returned receipt promises
    /// that the following range call serves the retained bytes without physical I/O.
    fn verified_block(&self, _: SnapshotLocation) -> Option<VerifiedBlockLocation> {
        None
    }

    /// Associate successful role-2 verification with the original retained bytes.
    /// Drop this receipt whenever those bytes or the representation change.
    fn retain_verified_block(&mut self, _: VerifiedBlockLocation) {}

    /// Forward a logical read, appending any nested P4 callbacks when requested.
    /// A direct range uses the logical interval as its physical interval.
    ///
    /// # Errors
    /// Returns a range failure or an allocation failure before issuing a callback.
    fn range_recorded(
        &mut self,
        start: u64,
        length: u64,
        limits: SnapshotBounds,
        usage: &mut SnapshotTraffic,
        _trace: Option<&mut Vec<ObjectRead>>,
    ) -> Result<Vec<u8>, SnapshotError> {
        self.range(start, length, limits, usage)
    }

    /// Return exactly the requested logical interval and charge every physical request and decode.
    ///
    /// # Errors
    /// Returns typed capacity, range, transport and integrity failures.
    fn range(
        &mut self,
        start: u64,
        length: u64,
        limits: SnapshotBounds,
        usage: &mut SnapshotTraffic,
    ) -> Result<Vec<u8>, SnapshotError>;
}
impl<R: FnMut(u64, &mut [u8]) -> io::Result<Option<usize>>> SnapshotRangeInput for R {
    fn range(
        &mut self,
        start: u64,
        length: u64,
        limits: SnapshotBounds,
        usage: &mut SnapshotTraffic,
    ) -> Result<Vec<u8>, SnapshotError> {
        let mut bytes = usage.request_buffer(length, limits)?;
        let got = self(start, &mut bytes)?.ok_or(SnapshotError::Withheld)?;
        if got != bytes.len() {
            return Err(SnapshotError::ResponseLength {
                expected: bytes.len(),
                received: got,
            });
        }
        Ok(bytes)
    }
}

impl SnapshotTraffic {
    pub(super) fn request_buffer(
        &mut self,
        length: u64,
        limits: SnapshotBounds,
    ) -> Result<Vec<u8>, SnapshotError> {
        let physical = self
            .physical
            .checked_add(length)
            .filter(|&n| {
                n <= limits.physical
                    && length <= limits.per_request
                    && self.requests < limits.requests
            })
            .ok_or(SnapshotError::Capacity)?;
        let count = usize::try_from(length).map_err(|_| SnapshotError::Capacity)?;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(count)?;
        bytes.resize(count, 0);
        self.physical = physical;
        self.requests += 1;
        Ok(bytes)
    }
}
