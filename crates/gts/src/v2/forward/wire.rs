// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use core::num::NonZeroU64;
use std::collections::TryReserveError;

use purrdf_hash::blake3::RecordHasher;
use purrdf_lex::allocation::try_boxed;
use purrdf_lex::cbor::{
    BoundedStructuralFramer, StructuralAdvance, StructuralError, StructuralPart,
};

use crate::v2::fields::Fields;
use crate::v2::frame::{ContentShape, ElidedContent, ElidedFields, SignatureShape};
use crate::v2::header::{ElidedHeader, OversizedResync};
use crate::v2::item::MapGeneration;
use crate::v2::link::frame_hasher;
use crate::v2::parity::{ParityClaim, forward::SpanHistory};
use crate::v2::{
    DIGEST_LENGTH, FRAME_FIELDS, FRAME_KIND, FrameEnvelope, FrameField, FrameType, Item, ItemKind,
    RESYNC_MAX_BYTES, StoredState, WireError,
};

use super::offsets::{Lengths, OffsetClaim};
use super::payload::StoredBytes;
use super::prefix::KeptPrefix;
use super::storage::Claim;

type Digest = [u8; DIGEST_LENGTH];
pub(super) type Predecessors = (Digest, Option<Digest>);
type IdentityHashes = [Option<(Digest, RecordHasher)>; 2];

const FIELDS: [FrameField; FRAME_FIELDS - 1] = [
    FrameField::FrameType,
    FrameField::Critical,
    FrameField::Transparent,
    FrameField::Content,
    FrameField::DecodedLength,
    FrameField::PayloadDigest,
    FrameField::Storage,
    FrameField::Payload,
    FrameField::Identifier,
    FrameField::Signatures,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Part {
    Prefix,
    Other,
    Field(FrameField),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Advance {
    pub(super) part: Part,
    pub(super) taken: usize,
    pub(super) part_end: bool,
    pub(super) item_end: bool,
}

#[derive(Debug)]
enum Walk {
    Prefix { array: bool },
    Other,
    Frame { index: usize },
    Done,
}

/// Walk a GTS item without keeping any of its bytes. For a frame envelope,
/// stop at each field so its consumer can cap and hash fields independently.
#[derive(Debug)]
pub(super) struct ItemFramer {
    framer: BoundedStructuralFramer,
    walk: Walk,
    first_map: Option<MapGeneration>,
    origin: u64,
    nesting_depth: usize,
    identifier: Digest,
    identifier_length: usize,
    indefinite_identifier: Option<bool>,
}

impl ItemFramer {
    const fn new(offset: u64, origin: u64, nesting_depth: usize) -> Self {
        Self {
            framer: BoundedStructuralFramer::new(offset, nesting_depth),
            walk: Walk::Prefix { array: false },
            first_map: None,
            origin,
            nesting_depth,
            identifier: [0; DIGEST_LENGTH],
            identifier_length: 0,
            indefinite_identifier: None,
        }
    }

    pub(super) fn reset(&mut self, offset: u64) {
        self.framer.reset_with_limit(offset, self.nesting_depth);
        self.walk = Walk::Prefix { array: false };
        self.first_map = None;
        self.identifier_length = 0;
        self.indefinite_identifier = None;
    }

    pub(super) const fn offset(&self) -> u64 {
        self.framer.offset()
    }

    pub(super) fn advance(&mut self, input: &[u8]) -> Result<Advance, StructuralError> {
        let (part, input) = match self.walk {
            Walk::Prefix { .. } => (Part::Prefix, &input[..input.len().min(1)]),
            Walk::Other => (Part::Other, input),
            Walk::Frame { index } => (Part::Field(FIELDS[index]), input),
            Walk::Done => {
                return Ok(Advance {
                    part: Part::Other,
                    taken: 0,
                    part_end: false,
                    item_end: true,
                });
            }
        };
        if self.offset() == self.origin {
            self.first_map = MapGeneration::candidate(input);
        }
        let advance = match &mut self.first_map {
            Some(map) if !matches!(map, MapGeneration::Decided(_)) => {
                self.framer.advance_with(input, |part| map.observe(part))?
            }
            _ if part == Part::Field(FrameField::Identifier)
                && *self
                    .indefinite_identifier
                    .get_or_insert_with(|| input.first() == Some(&0x5f)) =>
            {
                self.framer.advance_with(input, |fragment| {
                    if let StructuralPart::StringBytes(bytes) = fragment {
                        let start = self.identifier_length;
                        self.identifier_length = start.saturating_add(bytes.len());
                        if self.identifier_length <= DIGEST_LENGTH {
                            self.identifier[start..self.identifier_length].copy_from_slice(bytes);
                        }
                    }
                })?
            }
            _ => self.framer.advance(input)?,
        };
        let (taken, completed) = match advance {
            StructuralAdvance::Complete(taken) => (taken, true),
            _ => (input.len(), false),
        };
        let mut part_end = completed;
        let mut item_end = completed;
        match &mut self.walk {
            Walk::Prefix { array } => {
                if let Some(&byte) = input.first() {
                    if *array {
                        if byte == FRAME_KIND as u8 {
                            debug_assert!(!completed);
                            self.walk = Walk::Frame { index: 0 };
                            // The envelope array is depth one.
                            self.framer
                                .reset_with_limit(self.offset(), self.nesting_depth - 1);
                        } else {
                            self.walk = Walk::Other;
                        }
                        part_end = true;
                    } else if byte == 0x80 + FRAME_FIELDS as u8 {
                        *array = true;
                    } else {
                        self.walk = Walk::Other;
                        part_end = true;
                    }
                }
            }
            Walk::Frame { index } if completed => {
                *index += 1;
                item_end = *index == FIELDS.len();
                if !item_end {
                    self.framer
                        .reset_with_limit(self.offset(), self.nesting_depth - 1);
                }
            }
            _ => {}
        }
        if item_end {
            self.walk = Walk::Done;
        }
        Ok(Advance {
            part,
            taken,
            part_end,
            item_end,
        })
    }
}

/// Retain each frame field independently. The identity digest continues
/// through fields that cross the caller's retention ceiling.
#[derive(Debug)]
pub(super) struct FrameCapture {
    cap: u64,
    bytes: Vec<u8>,
    ends: [usize; FRAME_FIELDS],
    elision: ElidedFields,
    omitted: u16,
    identities: Option<IdentityHashes>,
    storage_shape: Option<Result<ContentShape, WireError>>,
    content_shape: Option<Result<ContentShape, WireError>>,
    /// The grammar of a registry three type over a code 21 to 26 content, beside the
    /// registry-free shape, until the segment's registry picks one.
    registered_shape: Option<Result<ContentShape, WireError>>,
    /// The grammar of the content as a reader of registry version one judges
    /// it for the framing test.
    framing_shape: Option<Result<ContentShape, WireError>>,
    signature_shape: Option<SignatureShape>,
    stored: Option<StoredBytes>,
}

impl FrameCapture {
    pub(super) fn new(cap: u64) -> Result<Self, TryReserveError> {
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(2)?;
        bytes.extend([0x80 + FRAME_FIELDS as u8, FRAME_KIND as u8]);
        let mut ends = [0; FRAME_FIELDS];
        ends[0] = 2;
        Ok(Self {
            cap,
            bytes,
            ends,
            elision: ElidedFields::default(),
            omitted: 0,
            identities: None,
            storage_shape: None,
            content_shape: None,
            registered_shape: None,
            framing_shape: None,
            signature_shape: None,
            stored: None,
        })
    }

    pub(super) fn receive(
        &mut self,
        field: FrameField,
        bytes: &[u8],
        field_end: bool,
        item_prefix: &[u8],
        predecessors: &impl Fn() -> Predecessors,
    ) -> Result<(), TryReserveError> {
        let index = field as usize;
        let limit = match field {
            FrameField::Content | FrameField::Signatures => self.cap,
            FrameField::Payload => self.cap.saturating_add(9),
            _ => 128,
        };
        let length = self.elision.lengths[index];
        let retain = limit.saturating_sub(length).min(bytes.len() as u64) as usize;
        if field == FrameField::Content && retain != bytes.len() && self.identities.is_none() {
            let start = self.ends[index - 1];
            self.content_shape = Some(self.frame_type().and_then(|frame_type| {
                let mut shape = ContentShape::new(frame_type, self.elision.start(field));
                shape.feed(&self.bytes[start..])?;
                Ok(shape)
            }));
            self.registered_shape = self
                .frame_type()
                .ok()
                .and_then(|code| {
                    FrameType::registered_content(code, crate::v2::snapshot::transport::REGISTRY)
                })
                .map(|kind| {
                    let mut shape = ContentShape::of_kind(kind, self.elision.start(field));
                    shape.feed(&self.bytes[start..])?;
                    Ok(shape)
                });
            self.framing_shape = Some(self.frame_type().and_then(|frame_type| {
                let mut shape = ContentShape::version_one(frame_type, self.elision.start(field));
                shape.feed(&self.bytes[start..])?;
                Ok(shape)
            }));
            let (primary, alternate) = predecessors();
            let retained = &self.bytes[self.ends[0]..];
            self.identities = Some(
                [Some(primary), alternate.filter(|other| *other != primary)].map(|candidate| {
                    candidate.map(|before| {
                        let mut hash = frame_hasher(&before);
                        hash.update(retained);
                        (before, hash)
                    })
                }),
            );
        }
        if field == FrameField::Content
            && let Some(Ok(shape)) = &mut self.content_shape
            && let Err(cause) = shape.feed(bytes)
        {
            self.content_shape = Some(Err(cause));
        }
        if field == FrameField::Content
            && let Some(Ok(shape)) = &mut self.framing_shape
            && let Err(cause) = shape.feed(bytes)
        {
            self.framing_shape = Some(Err(cause));
        }
        if field == FrameField::Content
            && let Some(shape) = &mut self.registered_shape
            && let Ok(open) = shape
            && let Err(cause) = open.feed(bytes)
        {
            *shape = Err(cause);
        }
        if field == FrameField::Storage && retain < bytes.len() {
            let shape = self.storage_shape.take().unwrap_or_else(|| {
                let mut shape = ContentShape::closed(self.elision.start(field));
                shape.feed(&self.bytes[self.ends[index - 1]..])?;
                Ok(shape)
            });
            self.storage_shape = Some(shape.and_then(|mut shape| {
                shape.feed(bytes)?;
                Ok(shape)
            }));
        }
        if field == FrameField::Signatures && retain < bytes.len() {
            let field_start = self.ends[index - 1];
            if self.omitted & (1 << index) == 0 {
                let mut shape = SignatureShape::new(self.elision.start(field));
                shape.feed(&self.bytes[field_start..])?;
                self.signature_shape = Some(shape);
                self.bytes.truncate(field_start);
            }
            if let Some(shape) = &mut self.signature_shape {
                shape.feed(bytes)?;
            }
        } else {
            self.bytes.try_reserve(retain)?;
            self.bytes.extend_from_slice(&bytes[..retain]);
        }
        if index <= FrameField::PayloadDigest as usize
            && let Some(identities) = &mut self.identities
        {
            for (_, hash) in identities.iter_mut().flatten() {
                hash.update(bytes);
            }
        }
        self.elision.lengths[index] += bytes.len() as u64;
        self.ends[index] = self.bytes.len();
        if field == FrameField::Storage && field_end {
            self.elision.closed_storage = self
                .storage_shape
                .take()
                .map(|shape| shape.and_then(ContentShape::finish));
            self.stored = StoredBytes::new(&self.bytes[self.ends[index - 1]..]);
        }
        if field == FrameField::Payload
            && let Some(stored) = &mut self.stored
        {
            stored.receive(&self.bytes[self.ends[index - 1]..], length, bytes);
        }
        if retain != bytes.len() {
            self.omitted |= 1 << index;
        }
        if field == FrameField::Signatures && field_end && self.omitted & (1 << index) != 0 {
            self.elision.signatures = self.signature_shape.take().map(SignatureShape::finish);
        }
        let content = FrameField::Content as usize;
        if field == FrameField::PayloadDigest
            && field_end
            && self.omitted & (1 << content) != 0
            && let Some(identities) = self.identities.take()
            && let Some(shape) = self.content_shape.take()
        {
            let shape = shape.and_then(ContentShape::finish);
            let registered = self.registered_shape.take().map_or(Ok(None), |shape| {
                shape.and_then(ContentShape::finish_valued)
            });
            let framing = self
                .framing_shape
                .take()
                .map_or(Ok(()), |shape| shape.and_then(ContentShape::finish));
            let start = self.elision.start(FrameField::Content);
            // A typed parity claim is at most 96 bytes. It and the valid
            // frame prefix before it both fit within the kept item prefix.
            let parity = if shape.is_ok()
                && self.frame_type() == Ok(FrameType::Parity as u64)
                && let Ok(length) = usize::try_from(self.elision.lengths[content])
            {
                item_prefix
                    .get(start..start.saturating_add(length))
                    .and_then(|bytes| ParityClaim::read(&mut Fields::at(bytes, start)).ok())
            } else {
                None
            };
            self.elision.content = Some(ElidedContent {
                shape,
                registered,
                framing,
                empty_record: self.elision.lengths[content] == 1
                    && item_prefix.get(start) == Some(&0x80),
                parity,
                identities: identities.map(|candidate| {
                    candidate.map(|(before, hash)| (before, *hash.finalize().as_bytes()))
                }),
            });
        }
        Ok(())
    }

    fn frame_type(&self) -> Result<u64, WireError> {
        Fields::at(&self.bytes[self.ends[0]..self.ends[1]], self.ends[0]).uint()
    }

    pub(super) fn envelope(&self) -> Option<FrameEnvelope<'_>> {
        if self.ends[FrameField::Signatures as usize] == 0 {
            return None;
        }
        let envelope = FrameEnvelope::new(&self.bytes, self.ends);
        Some(if self.omitted == 0 {
            envelope
        } else {
            envelope.with_elision(&self.elision)
        })
    }

    fn nontransparent(&self) -> Option<bool> {
        let index = FrameField::Transparent as usize;
        (self.elision.lengths[index] != 0).then(|| self.bytes[self.ends[index - 1]] != 0xf5)
    }

    pub(super) fn stored_check(&self, registry: NonZeroU64) -> Option<StoredState> {
        self.stored
            .as_ref()?
            .verdict(registry, self.length(FrameField::Payload))
    }

    pub(super) const fn length(&self, field: FrameField) -> u64 {
        self.elision.lengths[field as usize]
    }
}

#[derive(Debug)]
pub(super) struct InputItem {
    framer: ItemFramer,
    initial_nesting: InitialNesting,
    frame: Option<Box<FrameCapture>>,
    uncertain_span: Option<Box<SpanHistory<'static>>>,
    pub(super) prefix: KeptPrefix,
    stored_limit: u64,
    offsets: Option<Result<OffsetClaim, WireError>>,
    header: Option<Result<ElidedHeader, WireError>>,
    resync: Option<OversizedResync>,
}

/// A caller depth check for a possible initial v2 opener. Dispatch and
/// recovery continue under the format bound until the opener is recognized.
#[derive(Debug)]
enum InitialNesting {
    Disabled,
    Pending(usize),
    Checking(Box<OpenerDepth>),
}

#[derive(Debug)]
struct OpenerDepth {
    framer: BoundedStructuralFramer,
    limit: usize,
    cause: Option<StructuralError>,
}

#[derive(Debug)]
pub(super) enum InputStep {
    InFlight,
    Complete(usize),
    Lost(usize, StructuralError),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SpanInclusion {
    Ordinary,
    AwaitingFlag,
}

impl InputItem {
    pub(super) const fn new(start: u64, stored_limit: u64) -> Self {
        Self::starting_at(start, stored_limit, 0, crate::v2::NESTING_LIMIT)
    }

    /// An item at `start` in a stream whose first byte is at `origin`.
    pub(super) const fn starting_at(
        start: u64,
        stored_limit: u64,
        origin: u64,
        nesting_depth: usize,
    ) -> Self {
        let (framing_depth, initial_nesting) =
            if start == origin && nesting_depth < crate::v2::NESTING_LIMIT {
                (
                    crate::v2::NESTING_LIMIT,
                    InitialNesting::Pending(nesting_depth),
                )
            } else {
                (nesting_depth, InitialNesting::Disabled)
            };
        Self {
            framer: ItemFramer::new(start, origin, framing_depth),
            initial_nesting,
            frame: None,
            uncertain_span: None,
            prefix: KeptPrefix::new(start, stored_limit.saturating_add(RESYNC_MAX_BYTES as u64)),
            stored_limit,
            offsets: None,
            header: None,
            resync: None,
        }
    }

    pub(super) const fn nesting_depth(&self) -> usize {
        self.framer.nesting_depth
    }

    pub(super) fn admit_initial_opener(&self) -> Result<(), crate::v2::ReadFailure> {
        use crate::v2::ReadFailure;
        use purrdf_lex::cbor::DecodeErrorKind;

        if let InitialNesting::Checking(depth) = &self.initial_nesting
            && let Some(cause) = &depth.cause
        {
            return Err(match cause.kind() {
                DecodeErrorKind::Depth { .. } => ReadFailure::ItemDepth {
                    limit: depth.limit,
                    required: depth.limit + 1,
                    cause: cause.clone(),
                },
                _ => ReadFailure::Framing(cause.clone()),
            });
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn receive(
        &mut self,
        bytes: &[u8],
        predecessors: Predecessors,
    ) -> Result<InputStep, crate::v2::ReadFailure> {
        self.receive_with_lengths(bytes, || predecessors, None)
    }

    pub(super) fn receive_with_lengths(
        &mut self,
        bytes: &[u8],
        predecessors: impl Fn() -> Predecessors,
        lengths: Option<Lengths<'_>>,
    ) -> Result<InputStep, crate::v2::ReadFailure> {
        if let InitialNesting::Pending(limit) = self.initial_nesting
            && let Some(&first) = bytes.first()
        {
            self.initial_nesting = if first >> 5 == purrdf_lex::cbor::head::ARRAY {
                InitialNesting::Checking(try_boxed(OpenerDepth {
                    framer: BoundedStructuralFramer::new(self.prefix.start(), limit),
                    limit,
                    cause: None,
                })?)
            } else {
                InitialNesting::Disabled
            };
        }
        let mut consumed = 0;
        while consumed < bytes.len() {
            let at = self.framer.offset();
            let step = match self.framer.advance(&bytes[consumed..]) {
                Ok(step) => step,
                Err(cause) => {
                    let count = (self.framer.offset() - at) as usize;
                    self.prefix.append(&bytes[consumed..consumed + count])?;
                    return Ok(InputStep::Lost(consumed + count, cause));
                }
            };
            let part = &bytes[consumed..consumed + step.taken];
            if let InitialNesting::Checking(depth) = &mut self.initial_nesting
                && depth.cause.is_none()
            {
                depth.cause = depth.framer.advance(part).err();
            }
            self.prefix.append(part)?;
            if let Part::Field(field) = step.part {
                if self.frame.is_none() {
                    self.frame = Some(try_boxed(FrameCapture::new(self.stored_limit)?)?);
                }
                let frame = self
                    .frame
                    .as_mut()
                    .expect("a frame field follows its prefix");
                frame.receive(
                    field,
                    part,
                    step.part_end,
                    self.prefix.bytes(),
                    &predecessors,
                )?;
                if field == FrameField::Identifier
                    && step.part_end
                    && frame.omitted & (1 << field as usize) != 0
                    && frame.bytes[frame.ends[field as usize - 1]] == 0x5f
                    && self.framer.identifier_length == DIGEST_LENGTH
                {
                    frame.elision.identifier = Some(self.framer.identifier);
                }
            } else {
                self.observe_resync(at, part);
                if let Some(lengths) = lengths {
                    self.observe_offsets(at, part, lengths);
                }
                if self.prefix.whole().is_none() {
                    self.observe_elided_header(at, part);
                }
            }
            consumed += step.taken;
            if step.item_end {
                return Ok(InputStep::Complete(consumed));
            }
        }
        Ok(InputStep::InFlight)
    }

    pub(super) fn generation(&self) -> crate::v2::Generation {
        self.framer.first_map.as_ref().map_or_else(
            || {
                Item::opener_generation_prefix(self.prefix.bytes())
                    .unwrap_or(crate::v2::Generation::Unrecognized)
            },
            MapGeneration::generation,
        )
    }

    fn observe_offsets(&mut self, at: u64, part: &[u8], lengths: Lengths<'_>) {
        let mut part = part;
        if self.offsets.is_none() {
            let Some(prefix) = Item::offsets_prefix(self.prefix.bytes()) else {
                return;
            };
            if let Ok(skip) = prefix {
                let received = at - self.prefix.start();
                let excess = (skip as u64).saturating_sub(received) as usize;
                part = &part[excess.min(part.len())..];
            }
            self.offsets = Some(prefix.map(OffsetClaim::new));
        }
        if let Some(Ok(claim)) = &mut self.offsets
            && let Err(error) = claim.feed(part, lengths)
        {
            self.offsets = Some(Err(error));
        }
    }

    pub(super) fn storage_claim(&self, registry: NonZeroU64) -> Option<Claim> {
        if let Some(claim) = &self.offsets {
            return Some(Claim::Offsets(match claim {
                Ok(claim) => claim.finish(),
                Err(error) => Err(*error),
            }));
        }
        if self.prefix.whole().is_some() {
            return None;
        }
        match Item::classify_prefix(self.prefix.bytes(), registry).ok()? {
            ItemKind::Locator => Some(Claim::Locator(Item::locator_distance_prefix(
                self.prefix.bytes(),
            ))),
            ItemKind::SnapshotLocator => Some(Claim::SnapshotLocator(Item::read_locator(
                self.prefix.bytes(),
                6,
            ))),
            _ => None,
        }
    }

    fn observe_elided_header(&mut self, at: u64, bytes: &[u8]) {
        if self.header.is_none()
            && matches!(
                Item::classify_prefix(self.prefix.bytes(), NonZeroU64::MIN),
                Ok(ItemKind::Header)
            )
        {
            self.header = Some(ElidedHeader::from_prefix(self.prefix.bytes()));
        }
        if let Some(Ok(header)) = &mut self.header {
            header.receive(at - self.prefix.start(), bytes);
        }
    }

    pub(super) fn elided_opener(&self) -> Option<super::OpenerState> {
        if self.prefix.whole().is_some() {
            return None;
        }
        if let Some(header) = &self.header {
            return Some(
                match header.as_ref().map_err(|error| *error).and_then(|header| {
                    Ok(super::OpenerState::LinksUnavailable {
                        registry: header.registry,
                        hash_algorithm: header.hash,
                        profile: header.profile,
                        canonical: header.canonical,
                        lineage_ordinal: Some(header.lineage_ordinal()?),
                    })
                }) {
                    Ok(state) => state,
                    Err(error) => super::OpenerState::Unreadable(error),
                },
            );
        }
        self.resync
            .as_ref()
            .map(|opener| super::OpenerState::Unreadable(opener.finding()))
    }

    fn observe_resync(&mut self, at: u64, bytes: &[u8]) {
        const CAP: u64 = RESYNC_MAX_BYTES as u64;
        let relative = at - self.prefix.start();
        let skip = CAP.saturating_sub(relative) as usize;
        let Some(tail) = bytes.get(skip..).filter(|tail| !tail.is_empty()) else {
            return;
        };
        if self.resync.is_none()
            && relative <= CAP
            && matches!(
                Item::classify_prefix(self.prefix.bytes(), NonZeroU64::MIN),
                Ok(ItemKind::Resync)
            )
        {
            self.resync = Some(OversizedResync::new(
                &self.prefix.bytes()[..RESYNC_MAX_BYTES],
            ));
        }
        if let Some(resync) = &mut self.resync {
            resync.receive(self.prefix.bytes(), tail);
        }
    }

    pub(super) fn frame(&self) -> Option<&FrameCapture> {
        self.frame.as_deref()
    }

    pub(super) fn oversized_span(&mut self, registry: NonZeroU64) -> Option<SpanInclusion> {
        if self.prefix.whole().is_some() {
            return None;
        }
        let enters = self.frame.as_deref().map_or_else(
            || {
                Some(matches!(
                    Item::classify_prefix(self.prefix.bytes(), registry),
                    Err(_) | Ok(ItemKind::Unknown(_))
                ))
            },
            FrameCapture::nontransparent,
        );
        match enters {
            Some(true) => Some(SpanInclusion::Ordinary),
            None => Some(SpanInclusion::AwaitingFlag),
            Some(false) => {
                self.uncertain_span = None;
                None
            }
        }
    }

    pub(super) fn advance_oversized_span(
        &mut self,
        spans: &mut SpanHistory<'static>,
        inclusion: SpanInclusion,
        before: u64,
        bytes: &[u8],
    ) -> Result<Option<u64>, TryReserveError> {
        let start = spans.position();
        if let Some(branch) = &mut self.uncertain_span {
            branch.advance(bytes)?;
        } else {
            let kept = self.prefix.bytes();
            // Without a branch this is the first fragment past the kept prefix.
            let overlap = self.prefix.start() + kept.len() as u64 - before;
            let destination = if inclusion == SpanInclusion::Ordinary {
                spans.begin_item(self.prefix.start());
                &mut *spans
            } else {
                self.uncertain_span
                    .insert(try_boxed(spans.ordinary_branch(self.prefix.start())?)?)
                    .as_mut()
            };
            destination.advance(kept)?;
            destination.advance(&bytes[overlap as usize..])?;
        }
        if inclusion == SpanInclusion::Ordinary {
            if let Some(branch) = self.uncertain_span.take() {
                *spans = *branch;
            }
            return Ok(Some(start));
        }
        Ok(None)
    }

    pub(super) fn into_parts(self) -> (KeptPrefix, Option<Box<FrameCapture>>) {
        (self.prefix, self.frame)
    }

    pub(super) fn reset(&mut self, start: u64) {
        self.framer.reset(start);
        self.frame = None;
        self.uncertain_span = None;
        self.offsets = None;
        self.header = None;
        self.resync = None;
        self.prefix.reset(start);
    }
}

#[cfg(test)]
mod tests {
    use super::super::session::{Event, Stream};
    use crate::v2::{
        FrameField, FrameType, Header, Item, LinkState, MalformedReason, PayloadBudget,
        PayloadRefusal, PayloadState, ReadCapacity, SegmentWriter, StoredState,
    };

    use super::{FIELDS, InputItem, InputStep, ItemFramer, Part};
    use core::num::NonZeroU64;

    const REGISTRY: NonZeroU64 = NonZeroU64::MIN.saturating_add(1);

    #[test]
    fn forward_frame_fields_agree_with_complete_envelopes() {
        let mut writer = SegmentWriter::new(Vec::new()).unwrap();
        writer
            .add_blob(b"body with a break byte \xff", None)
            .unwrap();
        let bytes = writer.into_inner();
        let opener = Item::first(&bytes).unwrap().unwrap();
        let start = opener.bytes().len();
        let frame = Item::first(&bytes[start..])
            .unwrap()
            .unwrap()
            .frame()
            .unwrap()
            .unwrap();

        let mut walk = ItemFramer::new(0, 0, crate::v2::NESTING_LIMIT);
        let mut at = 0;
        loop {
            let step = walk.advance(&bytes[at..]).unwrap();
            assert!(matches!(step.part, Part::Prefix | Part::Other));
            at += step.taken;
            if step.item_end {
                break;
            }
        }
        assert_eq!(at, start);
        for chunk in [1, 11, 128] {
            let mut position = start;
            let mut field_start = start + 2;
            let mut observed = 0;
            walk.reset(start as u64);
            loop {
                let through = (position + chunk).min(bytes.len());
                let step = walk.advance(&bytes[position..through]).unwrap();
                position += step.taken;
                assert_eq!(walk.offset(), position as u64);
                if let Part::Field(field) = step.part
                    && step.part_end
                {
                    assert_eq!(field, FIELDS[observed]);
                    assert_eq!(&bytes[field_start..position], frame.field(field));
                    field_start = position;
                    observed += 1;
                }
                if step.item_end {
                    assert_eq!(position, bytes.len());
                    assert_eq!(observed, FIELDS.len());
                    break;
                }
            }
        }
    }

    #[test]
    fn oversized_stored_payload_keeps_the_original_link_and_field_length() {
        let mut writer = SegmentWriter::new(Vec::new()).unwrap();
        writer.add_blob(&[b'x'; 128], None).unwrap();
        let bytes = writer.into_inner();
        let opener = Item::first(&bytes).unwrap().unwrap();
        let predecessor = Header::decode(opener).unwrap().identifier().unwrap();
        let start = opener.bytes().len();
        let frame = Item::first(&bytes[start..])
            .unwrap()
            .unwrap()
            .frame()
            .unwrap()
            .unwrap();
        for cap in [48, 128] {
            let mut input = InputItem::new(0, cap);
            assert!(
                matches!(input.receive(&bytes, (predecessor, None)).unwrap(), InputStep::Complete(n) if n == start)
            );
            input.reset(start as u64);
            let mut position = start;
            loop {
                let chunk = &bytes[position..(position + 11).min(bytes.len())];
                match input.receive(chunk, (predecessor, None)).unwrap() {
                    InputStep::InFlight => position += chunk.len(),
                    InputStep::Complete(consumed) => {
                        assert_eq!(position + consumed, bytes.len());
                        break;
                    }
                    InputStep::Lost(consumed, error) => {
                        panic!("lost framing after {consumed} bytes: {error}")
                    }
                }
            }
            assert_eq!(input.prefix.start(), start as u64);
            assert_eq!(input.prefix.end(), bytes.len() as u64);
            assert_eq!(input.prefix.bytes(), &bytes[start..]);
            assert_eq!(input.prefix.whole().unwrap(), &bytes[start..]);
            let retained = input.frame().unwrap();
            assert_eq!(retained.length(FrameField::Payload), 130);
            let identifier = frame
                .check_link(&predecessor, None, REGISTRY)
                .computed_identifier
                .unwrap();
            assert_eq!(
                retained
                    .envelope()
                    .unwrap()
                    .check_link(&predecessor, None, REGISTRY)
                    .computed_identifier,
                Some(identifier),
            );
            if cap == 48 {
                let compact = retained.envelope().unwrap();
                assert_eq!(compact.elided_payload_length(), Some(130));
                assert_eq!(
                    compact.start(FrameField::Identifier),
                    frame.start(FrameField::Identifier)
                );
            } else {
                assert_eq!(retained.envelope().unwrap().bytes(), frame.bytes());
            }
        }
    }

    #[test]
    fn long_storage_extensions_and_segmented_identifiers_keep_their_wire_meaning() {
        use crate::v2::MalformedReason;
        use core::num::NonZeroU64;

        let mut writer = SegmentWriter::new(Vec::new()).unwrap();
        writer.add_blob(b"data", None).unwrap();
        let bytes = writer.into_inner();
        let opener = Item::first(&bytes).unwrap().unwrap();
        let predecessor = Header::decode(opener).unwrap().identifier().unwrap();
        let frame = Item::first(&bytes[opener.bytes().len()..])
            .unwrap()
            .unwrap()
            .frame()
            .unwrap()
            .unwrap();
        // Storage tag 4 is unknown to this reader (tag 3 is `stored_reference`).
        let mut storage = vec![0x82, 4, 0x59, 0x20, 0x00];
        storage.resize(storage.len() + 8192, 0);
        let mut identifier = vec![0x5f];
        identifier.resize(160, 0x40);
        identifier.extend_from_slice(frame.field(FrameField::Identifier));
        identifier.push(0xff);
        let hidden = frame.start(FrameField::Storage);
        let id = frame.start(FrameField::Identifier);
        let wire = [
            &frame.bytes()[..hidden],
            &storage,
            &frame.bytes()[frame.start(FrameField::Payload)..id],
            &identifier,
            frame.field(FrameField::Signatures),
        ]
        .concat();
        let mut capture = InputItem::new(opener.bytes().len() as u64, 64);
        for chunk in wire.chunks(7) {
            capture.receive(chunk, (predecessor, None)).unwrap();
        }
        let envelope = capture.frame().unwrap().envelope().unwrap();
        for registry in [
            NonZeroU64::MIN,
            NonZeroU64::new(2).unwrap(),
            NonZeroU64::new(4).unwrap(),
        ] {
            let checked = envelope
                .check(
                    &predecessor,
                    None,
                    registry,
                    &mut PayloadBudget::new(ReadCapacity::default().payload),
                )
                .unwrap();
            assert_eq!(checked.link.state, LinkState::Linked);
            if registry.get() <= crate::v2::REGISTRY_VERSION {
                assert_eq!(
                    checked.malformed.unwrap().reason,
                    MalformedReason::UnregisteredValue
                );
            } else {
                assert!(matches!(
                    checked.payload.state,
                    PayloadState::Unchecked(PayloadRefusal::UnknownStorage(4))
                ));
                let cause = checked.malformed.unwrap();
                assert_eq!(
                    (cause.reason, cause.offset),
                    (
                        MalformedReason::NotDeterministic,
                        id + storage.len() - frame.field(FrameField::Storage).len()
                    )
                );
            }
        }
    }

    #[test]
    fn elided_content_must_pass_the_whole_reader_grammar_before_witnessing_a_link() {
        use crate::v2::link::frame_hasher;

        let mut writer = SegmentWriter::new(Vec::new()).unwrap();
        writer.add_blob(b"first", None).unwrap();
        writer
            .add_blob(b"second", Some(&"é€🦀".repeat(1000)))
            .unwrap();
        let source = writer.into_inner();
        let opener = Item::first(&source).unwrap().unwrap();
        let predecessor = Header::decode(opener).unwrap().identifier().unwrap();
        let first_at = opener.bytes().len();
        let first = Item::first(&source[first_at..]).unwrap().unwrap();
        let next_at = first_at + first.bytes().len();
        let mut damaged_first = first.bytes().to_vec();
        let first_frame = first.frame().unwrap().unwrap();
        let computed = first_frame
            .check_link(&predecessor, None, REGISTRY)
            .computed_identifier
            .unwrap();
        let identifier = first_frame.start(FrameField::Identifier);
        damaged_first[identifier + 2] ^= 1;
        let first = Item::first(&damaged_first)
            .unwrap()
            .unwrap()
            .frame()
            .unwrap()
            .unwrap();
        let stored = first
            .check_link(&predecessor, None, REGISTRY)
            .stored_identifier
            .unwrap();
        let original = Item::first(&source[next_at..])
            .unwrap()
            .unwrap()
            .frame()
            .unwrap()
            .unwrap();
        let content = original.start(FrameField::Content);
        let identifier = original.start(FrameField::Identifier);
        let digest_end = original.start(FrameField::Storage);

        // Each mutation leaves the CBOR item boundaries intact.
        for mutation in [
            None,
            Some((content + 36, 1)),
            Some((content + 37, 0x59)),
            Some((original.start(FrameField::DecodedLength) - 1, 0xff)),
        ] {
            let mut next = original.bytes().to_vec();
            if let Some((offset, byte)) = mutation {
                next[offset] = byte;
            }
            let mut hash: purrdf_hash::blake3::Hasher = frame_hasher(&computed);
            hash.update(&next[2..digest_end]);
            next[identifier + 2..identifier + 34].copy_from_slice(hash.finalize().as_bytes());

            let expected = Item::first(&next)
                .unwrap()
                .unwrap()
                .frame()
                .unwrap()
                .unwrap();
            let expected_link = expected.check_link(&computed, None, REGISTRY);
            let parent_link = if mutation.is_none() {
                LinkState::Healed
            } else {
                LinkState::Broken
            };
            assert_eq!(
                first
                    .check_link(&predecessor, Some(&expected), REGISTRY)
                    .state,
                parent_link
            );
            assert_eq!(expected_link.identity_error.is_some(), mutation.is_some());

            for width in [1, 17, next.len()] {
                let mut input = InputItem::new(next_at as u64, 64);
                for chunk in next.chunks(width) {
                    input.receive(chunk, (stored, Some(computed))).unwrap();
                }
                let capture = input.frame().unwrap();
                let elided = capture.envelope().unwrap();
                assert!(elided.content_elision().is_some());
                assert_eq!(elided.check_link(&computed, None, REGISTRY), expected_link);
                assert_eq!(
                    first
                        .check_link(&predecessor, Some(&elided), REGISTRY)
                        .state,
                    parent_link
                );
            }
        }
    }

    #[test]
    fn compressed_stored_check_covers_octets_discarded_by_retention() {
        let source = include_bytes!("../../../tests/fixtures/v2/P1/stored-above-capacity.bin");
        let opener = Item::first(source).unwrap().unwrap();
        let header = Header::decode(opener).unwrap();
        let predecessor = header.identifier().unwrap();
        let start = opener.bytes().len();
        let frame = Item::first(&source[start..])
            .unwrap()
            .unwrap()
            .frame()
            .unwrap()
            .unwrap();
        let end = start + frame.bytes().len();
        let last_payload_byte =
            start + frame.start(FrameField::Payload) + frame.field(FrameField::Payload).len() - 1;
        let mut damaged = source[..end].to_vec();
        damaged[last_payload_byte] ^= 1;
        let stored_length = frame.read_field(FrameField::Payload).bytes().unwrap().len() as u64;
        let mut limits = ReadCapacity::default();
        limits.payload.stored_bytes_per_frame = 50;
        assert!(stored_length > limits.payload.stored_bytes_per_frame);
        for (input, expected) in [
            (&source[..end], StoredState::Matches),
            (&damaged[..], StoredState::Mismatch),
        ] {
            for width in [1, 11, 768] {
                let mut capture =
                    InputItem::new(start as u64, limits.payload.stored_bytes_per_frame);
                for slice in input[start..].chunks(width) {
                    assert!(matches!(
                        capture.receive(slice, (predecessor, None)).unwrap(),
                        InputStep::InFlight | InputStep::Complete(_)
                    ));
                }
                let captured = capture.frame().unwrap();
                let compact = captured.envelope().unwrap();
                assert!(compact.elided_payload_length().is_some());
                let registry = header.registry_version();
                let stored = captured.stored_check(registry);
                assert_eq!(stored, Some(expected));
                let wire = compact.check_wire(&predecessor, None, registry);
                assert!(wire.passes_framing());
                let checked = compact
                    .check_decoded_payload(
                        wire.payload,
                        stored,
                        &mut PayloadBudget::new(limits.payload),
                        &crate::v2::stored_reference::NoTargets,
                    )
                    .unwrap();
                assert_eq!(checked.stored, Some(expected));
                assert!(checked.malformed.is_none());
                assert!(
                    matches!(checked.state, PayloadState::Unchecked(PayloadRefusal::StoredSize(length)) if length == stored_length)
                );

                let mut stream = Stream::new(limits);
                let mut observed = None;
                for slice in input.chunks(width) {
                    stream
                        .feed(slice, |event| {
                            if let Event::Frame {
                                stored,
                                link,
                                offset,
                                length,
                                payload,
                                ..
                            } = event
                            {
                                assert_eq!((offset, length), (start as u64, (end - start) as u64));
                                assert_eq!(
                                    payload,
                                    crate::v2::PayloadOutcome::Unchecked(
                                        crate::v2::PayloadUnchecked::ExceedsCapacity
                                    )
                                );
                                observed = Some((stored, link.state));
                            }
                        })
                        .unwrap();
                }
                assert_eq!(observed, Some((Some(expected), LinkState::Linked)));
            }
        }

        limits.payload.stored_bytes_per_frame = stored_length;
        let mut capture = InputItem::new(start as u64, stored_length);
        assert!(matches!(
            capture
                .receive(&source[start..end], (predecessor, None))
                .unwrap(),
            InputStep::Complete(_)
        ));
        let retained = capture.frame().unwrap().envelope().unwrap();
        assert_eq!(retained.elided_payload_length(), None);
        let verified = retained
            .check(
                &predecessor,
                None,
                header.registry_version(),
                &mut PayloadBudget::new(limits.payload),
            )
            .unwrap();
        assert_eq!(verified.payload.stored, Some(StoredState::Matches));
        assert!(matches!(verified.payload.state, PayloadState::Verified(_)));
    }

    #[test]
    fn elided_indefinite_payload_preserves_wire_error() {
        let mut writer = SegmentWriter::new(Vec::new()).unwrap();
        writer.add_blob(&[b'a'; 128], None).unwrap();
        let source = writer.into_inner();
        let opener = Item::first(&source).unwrap().unwrap();
        let header = Header::decode(opener).unwrap();
        let start = opener.bytes().len();
        let frame = Item::first(&source[start..])
            .unwrap()
            .unwrap()
            .frame()
            .unwrap()
            .unwrap();
        let payload = frame.start(FrameField::Payload);
        let identifier = frame.start(FrameField::Identifier);
        let mut malformed = frame.bytes().to_vec();
        malformed.insert(identifier, 0xff);
        malformed.insert(payload, 0x5f);
        let full = Item::first(&malformed)
            .unwrap()
            .unwrap()
            .frame()
            .unwrap()
            .unwrap();
        let registry = header.registry_version();
        let error = full.payload_wire(registry).grammar_error().unwrap();

        let cap = 48;
        let mut input = InputItem::new(start as u64, cap);
        let predecessor = header.identifier().unwrap();
        assert!(matches!(
            input.receive(&malformed, (predecessor, None)).unwrap(),
            InputStep::Complete(_)
        ));
        let capture = input.frame().unwrap();
        let compact = capture.envelope().unwrap();
        assert!(compact.elided_payload_length().is_some());
        assert_eq!(compact.start(FrameField::Identifier), identifier + 2);
        assert_eq!(compact.payload_wire(registry).grammar_error(), Some(error));
        assert_eq!(capture.stored_check(registry), None);
    }

    #[test]
    fn elided_frame_keeps_its_witness_and_original_identifier_offset() {
        let mut writer = SegmentWriter::new(Vec::new()).unwrap();
        writer.add_blob(&[b'a'; 128], None).unwrap();
        writer.add_blob(b"witness", None).unwrap();
        let mut source = writer.into_inner();
        let start = Item::first(&source).unwrap().unwrap().bytes().len();
        let frame = Item::first(&source[start..])
            .unwrap()
            .unwrap()
            .frame()
            .unwrap()
            .unwrap();
        let boundary = start + frame.bytes().len();
        let identifier = start + frame.start(FrameField::Identifier);
        source[identifier + 2] ^= 1;

        let mut capacity = ReadCapacity::default();
        capacity.payload.stored_bytes_per_frame = 48;
        let mut stream = Stream::new(capacity);
        let mut links = Vec::new();
        stream
            .feed(&source[..boundary], |event| match event {
                Event::Provisional { link, .. } => links.push(link.state),
                Event::Frame { .. } => panic!("first frame settled before its witness"),
                _ => {}
            })
            .unwrap();
        assert_eq!(links, [LinkState::Broken]);
        stream
            .feed(&source[boundary..], |event| {
                if let Event::Frame { link, .. } = event {
                    links.push(link.state);
                }
            })
            .unwrap();
        assert_eq!(
            links,
            [LinkState::Broken, LinkState::Healed, LinkState::Linked]
        );
    }

    /// A registry-three `structural_index` frame with the given content
    /// record, an empty payload and an identifier of the wrong length.
    fn structural_frame(content: &[u8]) -> Vec<u8> {
        use purrdf_lex::cbor::head;

        let mut bytes = vec![0x8b, 2, FrameType::StructuralIndex as u8, 0xf4, 0xf4];
        bytes.extend_from_slice(content);
        head::write_head(&mut bytes, head::UNSIGNED, 0).unwrap();
        head::write_bytes(&mut bytes, &crate::v2::payload::payload_digest(&[])).unwrap();
        bytes.extend([0x81, 1]);
        head::write_bytes(&mut bytes, &[]).unwrap();
        head::write_bytes(&mut bytes, &[0; 31]).unwrap();
        bytes.push(0x80);
        bytes
    }

    /// Protects P1 section 3.1 and 5: a registry-three structural index whose
    /// content is not its record has the typed wire error and, with no usable
    /// stored identifier, no computed identifier, whether the reader keeps the
    /// content or elides it under a one-byte retention limit. The same bytes
    /// under registry two read code 21 as a closed value and keep their
    /// identifier, and a well-formed index keeps its identifier under both.
    #[test]
    fn a_structural_index_is_judged_by_its_own_grammar_when_content_is_elided() {
        let registry_three = NonZeroU64::MIN.saturating_add(2);
        let mut well_formed = vec![0x82, 2];
        purrdf_lex::cbor::head::write_bytes(&mut well_formed, &[0; 32]).unwrap();
        for (content, registry, typed, identified) in [
            (
                &[0x81, 0][..],
                registry_three,
                Some(MalformedReason::WrongLength),
                false,
            ),
            (&[0x81, 0][..], REGISTRY, None, true),
            (&well_formed[..], registry_three, None, true),
        ] {
            let bytes = structural_frame(content);
            let whole = Item::first(&bytes)
                .unwrap()
                .unwrap()
                .frame()
                .unwrap()
                .unwrap();
            let mut input = InputItem::new(0, 1);
            input.receive(&bytes, ([0; 32], None)).unwrap();
            let elided = input.frame().unwrap().envelope().unwrap();
            assert!(elided.content_elision().is_some());
            assert!(whole.content_elision().is_none());
            for envelope in [&whole, &elided] {
                let link = envelope.check_link(&[0; 32], None, registry);
                assert_eq!(
                    link.identity_error.map(|error| error.reason),
                    typed,
                    "{content:?} under registry {registry}"
                );
                assert_eq!(link.computed_identifier.is_some(), identified);
                assert_eq!(link.effective_identifier.is_some(), identified);
            }
        }
    }
}
