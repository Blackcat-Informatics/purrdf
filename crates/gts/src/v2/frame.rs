// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

mod content_shape;
mod signature_shape;

pub(super) use content_shape::{ContentShape, ValueRefusal};
pub(super) use signature_shape::SignatureShape;

use super::signature::SignatureRecord;
use core::num::NonZeroU64;

use super::fields::Fields;
use super::parity::ParityClaim;
use super::payload::PayloadWire;
use super::stored_reference::{NoTargets, ReferenceTargets};
use super::{
    CommitClaim, DIGEST_LENGTH, FRAME_FIELDS, LinkCheck, LinkState, MalformedReason, PayloadBudget,
    PayloadCheck, PayloadResourceError, PayloadState, REGISTRY_VERSION, ReadFailure, StoredState,
    VERSION_ONE, WireError,
};

/// Frame types of GTS registry version 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
#[non_exhaustive]
pub enum FrameType {
    /// Term dictionary records.
    Terms = 1,
    /// Dataset rows.
    Quads = 2,
    /// Reifier bindings.
    ReifierBindings = 3,
    /// Annotation rows.
    Annotations = 4,
    /// Declared empty graphs.
    EmptyGraphs = 5,
    /// Bindings.
    Bindings = 6,
    /// Suppressions.
    Suppress = 7,
    /// A blob chunk.
    Chunk = 8,
    /// A complete blob.
    Blob = 9,
    /// A blob reconstruction recipe.
    Recipe = 10,
    /// A value reconstruction recipe.
    Value = 11,
    /// An external object declaration.
    External = 12,
    /// A pack of members.
    Pack = 13,
    /// A commitment to the previous ordinary frames.
    Commit = 14,
    /// A directory of prior frames.
    Index = 15,
    /// Recovery parity.
    Parity = 16,
    /// P8 segment-key and recipient declarations.
    Keys = 17,
    /// P8 authenticated encrypted ordinary content.
    Sealed = 18,
    /// Native snapshot metadata or layout payload from the registry-three proposal.
    Snapshot = 19,
    /// Advanced certification of exact archive bytes.
    Certification = 20,
    /// A closing index that claims structure and no fold, from registry three.
    StructuralIndex = 21,
    /// A segment summary over an interval of ordinary frames, from registry three.
    Summary = 22,
    /// A fixed working-state slot, from registry three.
    StatePage = 23,
    /// An inert operation descriptor, from registry three.
    Executable = 24,
    /// A unit substring filter, from registry three.
    StringIndex = 25,
    /// Source postings over one family, from registry three.
    SourceIndex = 26,
}

impl FrameType {
    /// Resolve a core frame type through registry version two.
    #[must_use]
    pub const fn from_code(code: u64) -> Option<Self> {
        Some(match code {
            1 => Self::Terms,
            2 => Self::Quads,
            3 => Self::ReifierBindings,
            4 => Self::Annotations,
            5 => Self::EmptyGraphs,
            6 => Self::Bindings,
            7 => Self::Suppress,
            8 => Self::Chunk,
            9 => Self::Blob,
            10 => Self::Recipe,
            11 => Self::Value,
            12 => Self::External,
            13 => Self::Pack,
            14 => Self::Commit,
            15 => Self::Index,
            16 => Self::Parity,
            17 => Self::Keys,
            18 => Self::Sealed,
            _ => return None,
        })
    }

    pub(super) const fn registry_error(
        code: u64,
        known: Option<Self>,
        registry: NonZeroU64,
    ) -> Option<MalformedReason> {
        // P2-57: a type that a later version this reader implements assigns is
        // a forbidden combination in a segment that declares an earlier one.
        let later = known.is_none() && registry.get() < 3 && matches!(code, 19..=26);
        if later {
            Some(MalformedReason::ForbiddenCombination)
        } else if code == 0 || (known.is_none() && registry.get() <= REGISTRY_VERSION) {
            Some(MalformedReason::UnregisteredValue)
        } else if registry.get() == 1 && matches!(known, Some(Self::Keys | Self::Sealed)) {
            Some(MalformedReason::ForbiddenCombination)
        } else {
            None
        }
    }

    /// Resolve core types and the snapshot type when the segment declares its registry.
    #[must_use]
    pub const fn from_registry(code: u64, registry: NonZeroU64) -> Option<Self> {
        if registry.get() >= super::snapshot::transport::REGISTRY.get() {
            match code {
                19 => return Some(Self::Snapshot),
                20 => return Some(Self::Certification),
                21 => return Some(Self::StructuralIndex),
                22 => return Some(Self::Summary),
                23 => return Some(Self::StatePage),
                24 => return Some(Self::Executable),
                25 => return Some(Self::StringIndex),
                26 => return Some(Self::SourceIndex),
                _ => {}
            }
        }
        Self::from_code(code)
    }

    /// The type whose own content grammar `registry` applies to `code`: the
    /// types registry three assigns after the snapshot and certification.
    #[must_use]
    pub(super) const fn registered_content(code: u64, registry: NonZeroU64) -> Option<Self> {
        match Self::from_registry(code, registry) {
            Some(
                kind @ (Self::StructuralIndex
                | Self::Summary
                | Self::StatePage
                | Self::Executable
                | Self::StringIndex
                | Self::SourceIndex),
            ) => Some(kind),
            _ => None,
        }
    }

    /// Whether this is a closing index: the full `index` or a
    /// `structural_index`.
    #[must_use]
    pub const fn is_closing_index(self) -> bool {
        matches!(self, Self::Index | Self::StructuralIndex)
    }

    /// Whether a frame type code names a closing index under `registry`.
    ///
    /// Code 21 names a `structural_index` only from registry three; below it
    /// the frame is refused as a forbidden combination (see `registry_error`).
    #[must_use]
    pub const fn code_is_closing_index(code: u64, registry: NonZeroU64) -> bool {
        matches!(Self::from_registry(code, registry), Some(kind) if kind.is_closing_index())
    }

    /// The registry's critical flag.
    #[must_use]
    pub const fn critical(self) -> bool {
        !matches!(
            self,
            Self::Commit
                | Self::Index
                | Self::StructuralIndex
                | Self::Parity
                | Self::Keys
                | Self::Snapshot
                | Self::Certification
                | Self::Summary
                | Self::StatePage
                | Self::Executable
                | Self::StringIndex
                | Self::SourceIndex
        )
    }

    /// The registry's transparent flag.
    #[must_use]
    pub const fn transparent(self) -> bool {
        matches!(self, Self::Parity | Self::StatePage)
    }
}

/// An unimplemented frame type whose two flags satisfy the envelope grammar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnknownFrameType {
    /// The fold can continue past this frame.
    Noncritical(u64),
    /// The fold stops at this frame.
    Critical(u64),
}

/// Independent link and payload results and the first envelope diagnosis.
#[derive(Debug)]
#[non_exhaustive]
pub struct FrameCheck<'a> {
    /// Registered type resolved against the segment's declared registry.
    pub kind: Option<FrameType>,
    /// Element 1 when it is a deterministic unsigned integer.
    pub frame_type: Option<u64>,
    /// The result for an unimplemented type in a newer registry.
    pub unknown_type: Option<UnknownFrameType>,
    /// The link result.
    pub link: LinkCheck,
    /// The stored and decoded payload results.
    pub payload: PayloadCheck<'a>,
    /// The first envelope diagnosis in wire order, then the codec constraint.
    pub malformed: Option<WireError>,
    /// The count and root of a commit whose content can be read.
    pub commit_claim: Option<CommitClaim<'a>>,
    /// A recognized parity frame violates its envelope rules.
    pub parity_envelope_damaged: bool,
    pub(super) signatures_valid: bool,
}

/// Fields of a GTS v2 frame after the item kind, in wire order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum FrameField {
    /// The frame type code.
    FrameType = 1,
    /// The critical bit.
    Critical = 2,
    /// The transparent bit.
    Transparent = 3,
    /// The content record.
    Content = 4,
    /// The decoded payload length.
    DecodedLength = 5,
    /// The decoded payload digest.
    PayloadDigest = 6,
    /// The storage form.
    Storage = 7,
    /// The stored payload byte string.
    Payload = 8,
    /// The stored frame identifier.
    Identifier = 9,
    /// The signature list.
    Signatures = 10,
}

/// The original encodings of fields in a complete P1 §3.1 frame envelope.
///
/// A framed value may contain malformed fields. The original encodings
/// let a reader check fields in wire order and retain the identity preimage.
#[derive(Clone, Copy, Debug)]
pub struct FrameEnvelope<'a> {
    bytes: &'a [u8],
    ends: [usize; FRAME_FIELDS],
    elision: Option<&'a ElidedFields>,
}

/// Original field lengths and decisions that outlive the retained wire prefix.
#[derive(Debug, Default)]
pub(super) struct ElidedFields {
    pub(super) lengths: [u64; FRAME_FIELDS],
    pub(super) content: Option<ElidedContent>,
    pub(super) signatures: Option<ElidedSignatures>,
    pub(super) closed_storage: Option<Result<(), WireError>>,
    pub(super) identifier: Option<[u8; DIGEST_LENGTH]>,
}

impl ElidedFields {
    pub(super) fn start(&self, field: FrameField) -> usize {
        // The structural walker checked the frame extent in u64.
        usize::try_from(2 + self.lengths[1..field as usize].iter().sum::<u64>())
            .unwrap_or(usize::MAX)
    }
}

/// Link evidence retained while the original content bytes passed through.
#[derive(Debug)]
pub(super) struct ElidedContent {
    pub(super) shape: Result<(), WireError>,
    /// The grammar of a type that registry three assigns (codes 21 to 26),
    /// which a segment of registry three or later applies in place of
    /// `shape`, with the first enumeration value the registry does not assign.
    pub(super) registered: Result<Option<ValueRefusal>, WireError>,
    /// The content shape as a reader of registry version one judges it.
    pub(super) framing: Result<(), WireError>,
    pub(super) empty_record: bool,
    pub(super) parity: Option<ParityClaim>,
    pub(super) identities: [Option<([u8; DIGEST_LENGTH], [u8; DIGEST_LENGTH])>; 2],
}

/// Grammar and ordering checked against the original signature bytes.
#[derive(Debug)]
pub(super) struct ElidedSignatures {
    known_registry: Result<(), WireError>,
    later_registry: Result<(), WireError>,
}

pub(super) struct FrameWire<'a> {
    pub(super) kind: Option<FrameType>,
    pub(super) frame_type: Option<u64>,
    pub(super) unknown_type: Option<UnknownFrameType>,
    /// The frame is of unknown type because it holds a content value a later
    /// registry assigns; it stands only over a verified payload.
    later_unknown: Option<UnknownFrameType>,
    pub(super) link: LinkCheck,
    pub(super) payload: PayloadWire<'a>,
    pub(super) malformed: Option<WireError>,
    /// The envelope rules of the framing test, which every reader judges as a
    /// reader of registry version 1 does (P1 section 6.7, test 3).
    framing_error: Option<WireError>,
    pub(super) parity_envelope_damaged: bool,
    pub(super) signatures_valid: bool,
}

impl FrameWire<'_> {
    /// The frame type this read does not know, given whether the payload
    /// verified.
    pub(super) fn unknown(&self, verified: bool) -> Option<UnknownFrameType> {
        self.unknown_type
            .or_else(|| self.later_unknown.filter(|_| verified))
    }

    pub(super) fn decoded_snapshot_error(
        &self,
        envelope: &FrameEnvelope<'_>,
        decoded: Option<&[u8]>,
    ) -> Option<WireError> {
        if self.kind != Some(FrameType::Snapshot) {
            return None;
        }
        super::snapshot::transport::frame_role(
            envelope,
            decoded?,
            self.payload.compressed_length().is_some(),
        )
        .err()
    }

    fn snapshot_payload_error(
        &self,
        envelope: &FrameEnvelope<'_>,
        state: &PayloadState<'_>,
    ) -> Option<WireError> {
        match state {
            PayloadState::Verified(bytes) => self.decoded_snapshot_error(envelope, Some(bytes)),
            _ => None,
        }
    }

    pub(super) const fn passes_framing(&self) -> bool {
        !self.framing_damaged() && !self.framing_link_broken()
    }

    /// A field rule of the envelope or a damaged parity envelope fails the
    /// framing test, whatever the link.
    pub(super) const fn framing_damaged(&self) -> bool {
        self.framing_error.is_some() || self.parity_envelope_damaged
    }

    /// The link is `broken` as a reader of registry version one computes it.
    pub(super) const fn framing_link_broken(&self) -> bool {
        matches!(self.link.framing_state, LinkState::Broken)
    }
}

impl<'a> FrameEnvelope<'a> {
    pub(super) const fn new(bytes: &'a [u8], ends: [usize; FRAME_FIELDS]) -> Self {
        Self {
            bytes,
            ends,
            elision: None,
        }
    }

    pub(super) const fn with_elision(mut self, elision: &'a ElidedFields) -> Self {
        self.elision = Some(elision);
        self
    }

    pub(super) const fn has_elision(&self) -> bool {
        self.elision.is_some()
    }

    pub(super) fn content_elision(&self) -> Option<&ElidedContent> {
        self.elision?.content.as_ref()
    }

    pub(super) fn storage_shape(&self) -> Option<Result<(), WireError>> {
        self.elision?.closed_storage
    }

    pub(super) fn stored_identifier(&self) -> Option<[u8; DIGEST_LENGTH]> {
        self.elision
            .and_then(|fields| fields.identifier)
            .or_else(|| super::link::permissive_identifier(self.field(FrameField::Identifier)))
    }

    pub(super) const fn field_length(&self, field: FrameField) -> u64 {
        let index = field as usize;
        match self.elision {
            Some(elided) => elided.lengths[index],
            None => (self.ends[index] - self.ends[index - 1]) as u64,
        }
    }

    pub(super) const fn elided_payload_length(&self) -> Option<u64> {
        let index = FrameField::Payload as usize;
        let length = self.field_length(FrameField::Payload);
        if length > (self.ends[index] - self.ends[index - 1]) as u64 {
            Some(length)
        } else {
            None
        }
    }

    pub(super) const fn bytes(&self) -> &'a [u8] {
        self.bytes
    }

    pub(super) fn transparent(&self) -> bool {
        self.field(FrameField::Transparent) == [0xf5]
    }

    /// The original CBOR bytes of one field, including its head.
    #[must_use]
    pub fn field(&self, field: FrameField) -> &'a [u8] {
        let index = field as usize;
        &self.bytes[self.ends[index - 1]..self.ends[index]]
    }

    pub(super) fn start(&self, field: FrameField) -> usize {
        let index = field as usize;
        self.elision
            .map_or_else(|| self.ends[index - 1], |fields| fields.start(field))
    }

    pub(super) fn read_field(&self, field: FrameField) -> Fields<'a> {
        Fields::at(self.field(field), self.start(field))
    }

    /// The exact contiguous encoding of elements 1 through 6.
    #[must_use]
    pub fn identity_fields(&self) -> &'a [u8] {
        &self.bytes[self.ends[0]..self.ends[FrameField::PayloadDigest as usize]]
    }

    /// Check the envelope, link and payload independently.
    ///
    /// Supply the segment's registry and the read's shared budget. A witness
    /// must be the immediately following frame with final framing.
    ///
    /// # Errors
    /// Returns a host resource refusal for the bounded output buffer.
    pub fn check(
        &self,
        predecessor: &[u8; DIGEST_LENGTH],
        witness: Option<&Self>,
        registry: NonZeroU64,
        budget: &mut PayloadBudget,
    ) -> Result<FrameCheck<'a>, PayloadResourceError> {
        self.check_prepared(&self.check_wire(predecessor, witness, registry), budget)
    }

    pub(super) fn check_prepared(
        &self,
        wire: &FrameWire<'a>,
        budget: &mut PayloadBudget,
    ) -> Result<FrameCheck<'a>, PayloadResourceError> {
        self.check_prepared_with(wire, budget, &NoTargets)
    }

    /// The prepared check with the earlier ordinary frames of the segment
    /// in view for a `stored_reference` (P1-40c).
    pub(super) fn check_prepared_with(
        &self,
        wire: &FrameWire<'a>,
        budget: &mut PayloadBudget,
        targets: &dyn ReferenceTargets,
    ) -> Result<FrameCheck<'a>, PayloadResourceError> {
        let payload = self.check_payload_with(wire.payload, budget, targets)?;
        Ok(self.finish_prepared(wire, payload, budget))
    }

    pub(super) fn finish_prepared(
        &self,
        wire: &FrameWire<'a>,
        payload: PayloadCheck<'a>,
        budget: &PayloadBudget,
    ) -> FrameCheck<'a> {
        let payload_error = wire
            .snapshot_payload_error(self, &payload.state)
            .or(payload.malformed);
        let (malformed, commit_claim) = self.commit_claim(wire, payload_error, budget);
        FrameCheck {
            kind: wire.kind,
            frame_type: wire.frame_type,
            unknown_type: wire.unknown(matches!(payload.state, PayloadState::Verified(_))),
            link: wire.link,
            payload,
            malformed,
            commit_claim,
            parity_envelope_damaged: wire.parity_envelope_damaged,
            signatures_valid: wire.signatures_valid,
        }
    }

    /// The R11 check of a `state_page` or `executable` frame (P12-4) over its
    /// content record and, for a descriptor, its verified decoded payload.
    /// Other types have nothing to check.
    pub(super) fn working_state_error(
        &self,
        kind: FrameType,
        payload: &[u8],
        registry: NonZeroU64,
    ) -> Option<ReadFailure> {
        let checked = match kind {
            FrameType::StatePage => {
                let length = self.read_field(FrameField::DecodedLength).uint().ok()?;
                super::working::check_page(self.read_field(FrameField::Content), length, registry)
            }
            FrameType::Executable => {
                // Offsets of the descriptor are offsets in the frame: the
                // decoded bytes start after the byte-string head, or at the
                // stored field when the payload is compressed.
                let start = self.start(FrameField::Payload);
                let base = if self.payload_wire(registry).compressed_length().is_some() {
                    start
                } else {
                    start + purrdf_lex::cbor::head::head_len(payload.len() as u64)
                };
                super::working::check_descriptor(
                    self.read_field(FrameField::Content),
                    Fields::at(payload, base),
                    registry,
                )
            }
            // A content value the segment's own registry does not assign.
            FrameType::StringIndex | FrameType::SourceIndex => {
                let refusal = self
                    .content_value_refusal(kind as u64, registry)
                    .filter(|value| !(value.above && registry.get() > REGISTRY_VERSION))?;
                return Some(ReadFailure::Wire(WireError::new(
                    MalformedReason::UnregisteredValue,
                    refusal.offset,
                )));
            }
            _ => return None,
        };
        Some(working_failure(kind, &checked.err()?))
    }

    /// The R11 check of a `summary`, `string_index` or `source_index` frame at
    /// ordinary position `position` (P5-23a, P5-23d, P5-23g) over its content
    /// record and verified decoded payload. A passing frame advances the
    /// order held in `intervals`. Any other type passes unjudged.
    pub(super) fn index_error(
        &self,
        kind: FrameType,
        payload: &[u8],
        position: u64,
        registry: NonZeroU64,
        intervals: &mut super::summary::Intervals,
    ) -> Option<ReadFailure> {
        let content = self.read_field(FrameField::Content);
        let checked = match kind {
            FrameType::Summary => {
                super::summary::check(content, payload, position, registry, intervals)
            }
            FrameType::StringIndex => {
                super::summary::check_string_index(content, payload, registry, intervals)
            }
            FrameType::SourceIndex => {
                super::summary::check_source_index(content, payload, position, registry, intervals)
            }
            _ => return None,
        };
        checked.err().map(|failure| working_failure(kind, &failure))
    }

    pub(super) fn commit_claim(
        &self,
        wire: &FrameWire<'_>,
        payload_malformed: Option<WireError>,
        budget: &PayloadBudget,
    ) -> (Option<WireError>, Option<CommitClaim<'a>>) {
        let known = wire.kind;
        let mut malformed = wire
            .malformed
            .or_else(|| self.check_type_length(known))
            .or(payload_malformed);
        let mut commit_claim = None;
        if known == Some(FrameType::Commit)
            && malformed.is_none()
            && budget.admits_content(self.field_length(FrameField::Content))
        {
            match read_commit_claim(&mut self.read_field(FrameField::Content)) {
                Ok(claim) => commit_claim = Some(claim),
                Err(error) => malformed = Some(error),
            }
        }
        (malformed, commit_claim)
    }

    /// The count and root a commit frame's content claims.
    pub(super) fn commit_claim_content(&self) -> Result<CommitClaim<'a>, WireError> {
        read_commit_claim(&mut self.read_field(FrameField::Content))
    }

    pub(super) fn passes_framing_test(
        &self,
        predecessor: &[u8; DIGEST_LENGTH],
        witness: Option<&Self>,
        registry: NonZeroU64,
    ) -> bool {
        self.check_wire(predecessor, witness, registry)
            .passes_framing()
    }

    pub(super) fn check_repair(
        &self,
        predecessor: &[u8; DIGEST_LENGTH],
        registry: NonZeroU64,
        budget: &mut PayloadBudget,
        targets: &dyn ReferenceTargets,
    ) -> Result<Option<(LinkCheck, PayloadState<'a>)>, PayloadResourceError> {
        let link = self.check_link(predecessor, None, registry);
        if link.state != LinkState::Linked {
            return Ok(None);
        }
        let wire = self.payload_wire(registry);
        let stored = wire.stored_check();
        if stored == Some(StoredState::Mismatch) {
            return Ok(None);
        }
        let payload = self.check_decoded_payload(wire, stored, budget, targets)?;
        let passes = matches!(payload.state, PayloadState::Verified(_))
            || (stored == Some(StoredState::Matches)
                && matches!(payload.state, PayloadState::Unchecked(_)));
        Ok(passes.then_some((link, payload.state)))
    }

    pub(super) fn check_wire(
        &self,
        predecessor: &[u8; DIGEST_LENGTH],
        witness: Option<&Self>,
        registry: NonZeroU64,
    ) -> FrameWire<'a> {
        self.check_wire_with_link(self.check_link(predecessor, witness, registry), registry)
    }

    /// Judges the envelope of a frame whose link is already checked. The first
    /// malformed field is reported in this order: the outer fields, the link
    /// identity, the payload grammar, the link identifier, the signature
    /// records (element 10), the certification storage (element 7) and last
    /// the empty signature list of a certification frame.
    pub(super) fn check_wire_with_link(
        &self,
        link: LinkCheck,
        registry: NonZeroU64,
    ) -> FrameWire<'a> {
        let frame_type = self.read_field(FrameField::FrameType).uint();
        let critical = self.read_field(FrameField::Critical).boolean();
        let transparent = self.read_field(FrameField::Transparent).boolean();
        let known = frame_type
            .ok()
            .and_then(|code| FrameType::from_registry(code, registry));
        let outer = self.check_outer_fields(frame_type, known, critical, transparent, registry);
        let unknown_type = match (frame_type, known, critical, transparent) {
            (Ok(code @ 1..), None, Ok(critical), Ok(_)) if registry.get() > REGISTRY_VERSION => {
                Some(if critical {
                    UnknownFrameType::Critical(code)
                } else {
                    UnknownFrameType::Noncritical(code)
                })
            }
            _ => None,
        };
        let signature_error = self.check_signatures(registry).err();
        let payload = self.payload_wire(registry);
        let envelope_error = outer
            .err()
            .or(link.identity_error)
            .or_else(|| payload.grammar_error())
            .or(link.identifier_error)
            .or(signature_error)
            .or_else(|| self.plain_storage_error(known))
            .or_else(|| self.empty_signatures_error(known));
        // P2-62: a content value that only a later registry assigns makes the
        // frame of a later segment a frame of unknown type, once its payload
        // verifies. The value of the segment's own registry is judged by the
        // frame's content step, which the framing test does not run.
        let later_value = match frame_type {
            Ok(code) if envelope_error.is_none() && link.state != LinkState::Broken => self
                .content_value_refusal(code, registry)
                .filter(|value| value.above && registry.get() > REGISTRY_VERSION),
            _ => None,
        };
        let malformed = envelope_error;
        let framing_error =
            self.framing_error(frame_type, (critical, transparent), &link, registry);
        let later_unknown = match (later_value, frame_type, critical) {
            (Some(_), Ok(code), Ok(critical)) if malformed.is_none() => Some(if critical {
                UnknownFrameType::Critical(code)
            } else {
                UnknownFrameType::Noncritical(code)
            }),
            _ => None,
        };
        let parity_envelope_damaged = known == Some(FrameType::Parity)
            && (malformed.is_some()
                || self.field(FrameField::Storage) != [0x81, 1]
                || self.field_length(FrameField::Signatures) != 1);
        FrameWire {
            kind: known,
            frame_type: frame_type.ok(),
            unknown_type,
            later_unknown,
            link,
            payload,
            malformed,
            framing_error,
            parity_envelope_damaged,
            signatures_valid: signature_error.is_none(),
        }
    }

    /// The field rules of the envelope as a reader of registry version 1
    /// knows them (P1 section 6.7, test 3): a frame type above version 1 has
    /// only the fields every frame has, so its flags and the shape of its
    /// content as a closed value are all that is judged of it. The storage,
    /// the signature list and the identifier are judged as version 1 judges
    /// them, whatever the registry of the segment.
    fn framing_error(
        &self,
        frame_type: Result<u64, WireError>,
        flags: (Result<bool, WireError>, Result<bool, WireError>),
        link: &LinkCheck,
        registry: NonZeroU64,
    ) -> Option<WireError> {
        let code = match frame_type {
            Ok(code) => code,
            Err(error) => return Some(error),
        };
        // Registry version 1 assigns the types 1 to 16.
        let known = FrameType::from_code(code).filter(|_| code <= 16);
        if code == 0 {
            return Some(WireError::new(
                MalformedReason::UnregisteredValue,
                self.start(FrameField::FrameType),
            ));
        }
        let (critical, transparent) = flags;
        let critical = match critical {
            Ok(critical) => critical,
            Err(error) => return Some(error),
        };
        if known.is_some_and(|kind| kind.critical() != critical) {
            return Some(WireError::new(
                MalformedReason::ForbiddenCombination,
                self.start(FrameField::Critical),
            ));
        }
        let transparent = match transparent {
            Ok(transparent) => transparent,
            Err(error) => return Some(error),
        };
        if known.is_some_and(|kind| kind.transparent() != transparent) {
            return Some(WireError::new(
                MalformedReason::ForbiddenCombination,
                self.start(FrameField::Transparent),
            ));
        }
        self.check_framing_identity()
            .err()
            .or_else(|| self.framing_payload_wire(registry).grammar_error())
            .or_else(|| self.check_signatures_as(registry, VERSION_ONE).err())
            .or(link.identifier_error)
    }

    /// The identity fields as a reader of registry version one types them:
    /// the content of a frame type above version one is a closed value.
    pub(super) fn check_framing_identity(&self) -> Result<(), WireError> {
        let frame_type = self.read_field(FrameField::FrameType).uint()?;
        self.read_field(FrameField::Critical).boolean()?;
        self.read_field(FrameField::Transparent).boolean()?;
        if let Some(content) = self.content_elision() {
            content.framing?;
        } else {
            let fields = self.read_field(FrameField::Content);
            let mut shape = ContentShape::version_one(frame_type, fields.offset());
            shape.feed(fields.remaining())?;
            shape.finish()?;
        }
        self.read_field(FrameField::DecodedLength).uint()?;
        self.read_field(FrameField::PayloadDigest)
            .fixed_bytes::<DIGEST_LENGTH>()?;
        Ok(())
    }

    fn check_outer_fields(
        &self,
        frame_type: Result<u64, WireError>,
        known: Option<FrameType>,
        critical: Result<bool, WireError>,
        transparent: Result<bool, WireError>,
        registry: NonZeroU64,
    ) -> Result<(), WireError> {
        let code = frame_type?;
        if let Some(reason) = FrameType::registry_error(code, known, registry) {
            return Err(WireError::new(reason, self.start(FrameField::FrameType)));
        }
        let critical = critical?;
        if known.is_some_and(|kind| kind.critical() != critical) {
            return Err(WireError::new(
                MalformedReason::ForbiddenCombination,
                self.start(FrameField::Critical),
            ));
        }
        let transparent = transparent?;
        if known.is_some_and(|kind| kind.transparent() != transparent) {
            return Err(WireError::new(
                MalformedReason::ForbiddenCombination,
                self.start(FrameField::Transparent),
            ));
        }
        if matches!(known, Some(FrameType::Snapshot | FrameType::Certification))
            && !self.content_elision().map_or_else(
                || self.field(FrameField::Content) == [0x80],
                |content| content.empty_record,
            )
        {
            return Err(WireError::new(
                MalformedReason::ForbiddenCombination,
                self.start(FrameField::FrameType),
            ));
        }
        Ok(())
    }

    /// A certification, working-state, unit-filter or source-index frame
    /// stores its payload plainly (element 7). The check follows the
    /// signature record check and precedes the empty signature list check.
    fn plain_storage_error(&self, known: Option<FrameType>) -> Option<WireError> {
        (matches!(
            known,
            Some(
                FrameType::Certification
                    | FrameType::StatePage
                    | FrameType::Executable
                    | FrameType::StringIndex
                    | FrameType::SourceIndex
            )
        ) && self.field(FrameField::Storage) != [0x81, 1])
        .then(|| {
            WireError::new(
                MalformedReason::ForbiddenCombination,
                self.start(FrameField::Storage),
            )
        })
    }

    /// A certification frame carries no signature of its own (element 10);
    /// its evidence lives inside the payload. A working-state page carries
    /// none either.
    fn empty_signatures_error(&self, known: Option<FrameType>) -> Option<WireError> {
        (matches!(known, Some(FrameType::Certification | FrameType::StatePage))
            && self.field_length(FrameField::Signatures) != 1)
            .then(|| {
                WireError::new(
                    MalformedReason::ForbiddenCombination,
                    self.start(FrameField::Signatures),
                )
            })
    }

    fn check_type_length(&self, known: Option<FrameType>) -> Option<WireError> {
        let length = self.read_field(FrameField::DecodedLength).uint().ok()?;
        let offset = self.start(FrameField::DecodedLength);
        check_type_length(known?, length, offset).err()
    }

    pub(super) fn check_signatures(&self, registry: NonZeroU64) -> Result<(), WireError> {
        self.check_signatures_as(registry, REGISTRY_VERSION)
    }

    /// The signature list as a reader of version `reader` judges it in a
    /// segment of `registry`.
    pub(super) fn check_signatures_as(
        &self,
        registry: NonZeroU64,
        reader: u64,
    ) -> Result<(), WireError> {
        if let Some(signatures) = self.elision.and_then(|fields| fields.signatures.as_ref()) {
            return if registry.get() <= reader {
                signatures.known_registry
            } else {
                signatures.later_registry
            };
        }
        check_signature_list(
            self.field(FrameField::Signatures),
            self.start(FrameField::Signatures),
            registry,
            reader,
        )
    }

    pub(super) fn check_identity_shape(&self, registry: NonZeroU64) -> Result<(), WireError> {
        let frame_type = self.read_field(FrameField::FrameType).uint()?;
        self.read_field(FrameField::Critical).boolean()?;
        self.read_field(FrameField::Transparent).boolean()?;
        self.check_content(frame_type, registry)?;
        self.read_field(FrameField::DecodedLength).uint()?;
        self.read_field(FrameField::PayloadDigest)
            .fixed_bytes::<DIGEST_LENGTH>()?;
        Ok(())
    }

    /// The content grammar of `frame_type` under `registry`: codes 21 to 26
    /// take their own grammar only where the registry defines them, and are
    /// closed values elsewhere. An enumeration value that the registry does not
    /// assign leaves the record well typed and is returned for the caller to
    /// judge.
    fn check_content(
        &self,
        frame_type: u64,
        registry: NonZeroU64,
    ) -> Result<Option<ValueRefusal>, WireError> {
        let registered = FrameType::registered_content(frame_type, registry);
        if let Some(content) = self.content_elision() {
            return if registered.is_some() {
                content.registered
            } else {
                content.shape.map(|()| None)
            };
        }
        let fields = self.read_field(FrameField::Content);
        if let Some(kind) = registered {
            let mut shape = ContentShape::of_kind(kind, fields.offset());
            shape.feed(fields.remaining())?;
            shape.finish_valued()
        } else {
            check_content_shape(frame_type, fields).map(|()| None)
        }
    }

    /// The first enumeration value of the content record that the registry
    /// does not assign, for a record that is well typed.
    fn content_value_refusal(&self, frame_type: u64, registry: NonZeroU64) -> Option<ValueRefusal> {
        self.check_content(frame_type, registry).ok().flatten()
    }

    pub(super) fn check_range_head(&self, registry: NonZeroU64) -> Result<(), WireError> {
        let frame_type = self.read_field(FrameField::FrameType).uint();
        let known = frame_type
            .ok()
            .and_then(|code| FrameType::from_registry(code, registry));
        self.check_outer_fields(
            frame_type,
            known,
            self.read_field(FrameField::Critical).boolean(),
            self.read_field(FrameField::Transparent).boolean(),
            registry,
        )?;
        self.check_identity_shape(registry)?;
        self.check_range_storage(registry)?;
        self.check_type_length(known).map_or(Ok(()), Err)
    }
}

pub(super) fn check_type_length(
    kind: FrameType,
    length: u64,
    offset: usize,
) -> Result<(), WireError> {
    let invalid = match kind {
        FrameType::Chunk => length == 0,
        FrameType::External | FrameType::Commit => length != 0,
        _ => false,
    };
    if invalid {
        return Err(WireError::new(MalformedReason::OutOfRange, offset));
    }
    Ok(())
}

// P6 section 1 fixes this value independently of reader capacity and registry.
const SIGNATURE_ORDER_PREFIX: usize = 3373;

fn check_signature_list(
    bytes: &[u8],
    base: usize,
    registry: NonZeroU64,
    reader: u64,
) -> Result<(), WireError> {
    let mut fields = Fields::at(bytes, base);
    let count = fields.array()?;
    let mut previous = None;
    for _ in 0..count {
        let start = fields.offset();
        let record = fields.remaining();
        let signature = SignatureRecord::read_as(&mut fields, registry, reader)?;
        let size = record.len() - fields.remaining().len();
        let key = &record[..size - signature.value.len().saturating_sub(SIGNATURE_ORDER_PREFIX)];
        if previous.is_some_and(|previous| previous >= key) {
            return Err(WireError::new(MalformedReason::UnorderedOrRepeated, start));
        }
        previous = Some(key);
    }
    Ok(())
}

pub(super) fn check_content_shape(frame_type: u64, fields: Fields<'_>) -> Result<(), WireError> {
    let mut shape = ContentShape::new(frame_type, fields.offset());
    shape.feed(fields.remaining())?;
    shape.finish()
}

fn read_commit_claim<'a>(fields: &mut Fields<'a>) -> Result<CommitClaim<'a>, WireError> {
    let (count, root) = fields.count_and_digest()?;
    Ok(CommitClaim { count, root })
}

/// The read failure of a content check that did not pass.
fn working_failure(kind: FrameType, failure: &super::working::Working) -> ReadFailure {
    match failure {
        super::working::Working::Malformed(error) => ReadFailure::Wire(*error),
        super::working::Working::Later(offset) => {
            ReadFailure::Content(super::ContentError::UnknownEnumeration {
                code: kind as u64,
                offset: *offset,
            })
        }
    }
}
