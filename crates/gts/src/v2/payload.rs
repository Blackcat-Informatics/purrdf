// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use core::fmt;
use core::num::NonZeroU64;
use std::borrow::Cow;
use std::collections::TryReserveError;

use purrdf_hash::blake3::Hasher;
use purrdf_lex::cbor::{DecodeErrorKind, head};
use purrdf_zstd::decoding::{FrameDecoder, errors::FrameDecoderError};

use super::fields::Fields;
use super::item::Item;
use super::stored_reference::{self, NoTargets, ReferenceTargets, TargetLookup};
use super::{
    DIGEST_LENGTH, FrameEnvelope, FrameField, MalformedReason, REGISTRY_VERSION, VERSION_ONE,
    WireError,
};

pub(super) const STORED_CHECK_LENGTH: usize = 16;
pub(super) const ZSTD: u64 = 1;

/// Three byte limits used by the P1 payload check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PayloadCapacity {
    /// Limit on each stored payload, encoded content and encoded signature list.
    pub stored_bytes_per_frame: u64,
    /// Limit on the declared decoded length of a single frame.
    pub decoded_bytes_per_frame: u64,
    /// Limit on the aggregate declared decoded length.
    pub decoded_bytes_per_read: u64,
}

#[cfg(test)]
std::thread_local! {
    pub(super) static REFERENCE_LOOKUPS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    pub(super) static DECOMPRESSIONS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

impl PayloadCapacity {
    /// Whether every payload dimension has a finite ceiling.
    #[must_use]
    pub const fn is_finite(self) -> bool {
        self.stored_bytes_per_frame != u64::MAX
            && self.decoded_bytes_per_frame != u64::MAX
            && self.decoded_bytes_per_read != u64::MAX
    }
}

/// Shared decoded-length accounting across all frames of a read.
#[derive(Clone, Debug)]
pub struct PayloadBudget {
    capacity: PayloadCapacity,
    charged: u64,
    refused: bool,
    recovery_only: bool,
    pub(super) marks: Option<super::MarkLimits>,
    scope: Option<super::read::ScopeTotal>,
    // P3 and P5 field values decided before the payload's first byte.
    next_term: Option<u128>,
    summaries: std::ops::Range<u64>,
}

#[derive(Clone, Copy)]
pub(super) struct CandidateRefusal {
    pub(super) offset: usize,
    pub(super) length: usize,
    pub(super) requested_total: u64,
}

impl PayloadBudget {
    /// Begin a read with the supplied byte limits.
    #[must_use]
    pub const fn new(capacity: PayloadCapacity) -> Self {
        Self {
            capacity,
            charged: 0,
            refused: false,
            recovery_only: false,
            marks: None,
            scope: None,
            next_term: None,
            summaries: 0..u64::MAX,
        }
    }

    pub(super) fn begin_scope(
        &mut self,
        header: super::Header<'_>,
        formed: &mut super::FormedBudget,
    ) -> Option<super::MarkLimits> {
        let limits = self.marks.filter(|_| {
            header
                .resync()
                .is_some_and(|declaration| declaration.hostile_scope)
        });
        self.scope = limits.map(|m| super::read::ScopeTotal::new(m.payload.decoded_bytes_per_read));
        formed.begin_scope(limits);
        limits
    }

    pub(super) const fn recovery_only(&mut self) {
        self.recovery_only = true;
    }

    /// Supply the segment prefix for precedence within this frame, including
    /// its sealed inner content. A standalone frame has only local checks.
    pub(super) const fn at_frame(&mut self, next_term: u128, summaries: std::ops::Range<u64>) {
        self.next_term = Some(next_term);
        self.summaries = summaries;
    }

    pub(super) const fn accept_charges(&mut self, checked: &Self) {
        self.charged = checked.charged;
        self.refused = checked.refused;
        self.scope = checked.scope;
    }

    /// The bytes charged to the read before its first total refusal.
    #[must_use]
    pub const fn charged(&self) -> u64 {
        self.charged
    }

    pub(super) const fn admits_content(&self, length: u64) -> bool {
        length <= self.capacity.stored_bytes_per_frame
    }

    // A structural append walk admits no ordinary frame data. P5 parity
    // candidates still use the declared per-frame limits and recovery total.
    fn admit_frame(&mut self, lengths: [u64; 3], decoded: u64) -> Result<u64, PayloadRefusal> {
        if self.recovery_only {
            return Err(PayloadRefusal::StoredSize(lengths[1]));
        }
        let charge = self.admit(lengths, decoded)?;
        self.admit_scope(lengths, decoded).inspect_err(|_| {
            // THE TOTAL stands even when the mark refuses this frame.
            self.charged = charge;
        })?;
        Ok(charge)
    }

    // P7 §2.1. Only an accepted frame belongs to the scope, including
    // a parity resumption that already paid the global charge in the scan.
    pub(super) fn admit_scope(
        &mut self,
        lengths: [u64; 3],
        decoded: u64,
    ) -> Result<(), PayloadRefusal> {
        if let (Some(mark), Some(scope)) = (self.marks, &mut self.scope) {
            Self::sizes(mark.payload, lengths, decoded)?;
            scope
                .charge(decoded)
                .map_err(PayloadRefusal::TotalDecoded)?;
        }
        Ok(())
    }

    fn sizes(
        capacity: PayloadCapacity,
        lengths: [u64; 3],
        decoded: u64,
    ) -> Result<(), PayloadRefusal> {
        for count in lengths {
            if count > capacity.stored_bytes_per_frame {
                return Err(PayloadRefusal::StoredSize(count));
            }
        }
        if decoded > capacity.decoded_bytes_per_frame {
            return Err(PayloadRefusal::DecodedSize(decoded));
        }
        Ok(())
    }

    fn admit(&mut self, lengths: [u64; 3], decoded: u64) -> Result<u64, PayloadRefusal> {
        Self::sizes(self.capacity, lengths, decoded)?;
        self.admit_total(decoded)
            .map_err(PayloadRefusal::TotalDecoded)
    }

    pub(super) const fn total_refused(&self) -> bool {
        self.refused
    }

    pub(super) fn charge_resync(&mut self, decoded: u64) -> Result<(), u64> {
        self.charged = self.admit_total(decoded)?;
        Ok(())
    }

    pub(super) fn charge_parity_candidate(&mut self, length: u64) -> Result<(), PayloadRefusal> {
        self.charged = self.admit([length, 0, 0], length)?;
        Ok(())
    }

    pub(super) fn charge_inner(&mut self, decoded: u64) -> Result<(), PayloadRefusal> {
        self.charged = self.admit_frame([0; 3], decoded)?;
        Ok(())
    }
    fn admit_total(&mut self, decoded: u64) -> Result<u64, u64> {
        let total = self.charged.checked_add(decoded);
        if !self.refused
            && let Some(total) = total
            && total <= self.capacity.decoded_bytes_per_read
        {
            return Ok(total);
        }
        self.refused = true;
        Err(total.unwrap_or(u64::MAX))
    }
}

/// Result of the check over the original stored bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoredState {
    /// The computed stored check equals the declared check.
    Matches,
    /// The computed stored check differs from the declared check.
    Mismatch,
}

/// A payload that was left unchecked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PayloadRefusal {
    /// First stored payload, content or signature length above the limit.
    StoredSize(u64),
    /// Declared decoded length above the per-frame limit.
    DecodedSize(u64),
    /// Declared aggregate decoded length, saturated to the wire count range.
    TotalDecoded(u64),
    /// An unimplemented codec in a newer registry.
    UnknownCodec(u64),
    /// An unimplemented storage alternative in a newer registry.
    UnknownStorage(u64),
    /// A decoded payload holding an item nested deeper than the nesting
    /// bound. The payload is not interpreted.
    NestingDepth,
    /// A `stored_reference` whose otherwise eligible target was itself left
    /// unchecked. The target's own finding identifies the refusal, so the
    /// reference carries no finding of its own.
    Inherited {
        /// The target's ordinary position in the segment.
        position: u64,
        /// Whether the target was refused for an unknown codec or storage
        /// rather than for capacity.
        unknown_codec: bool,
    },
}

impl PayloadRefusal {
    /// Whether the refusal is an unknown codec or storage, directly or
    /// through a reference target, rather than a capacity limit.
    #[must_use]
    pub const fn is_unknown_codec(self) -> bool {
        matches!(
            self,
            Self::UnknownCodec(_)
                | Self::UnknownStorage(_)
                | Self::Inherited {
                    unknown_codec: true,
                    ..
                }
        )
    }
}

/// A failed payload check under P1 §5.4.
#[derive(Debug)]
#[non_exhaustive]
pub enum PayloadDamage {
    /// A payload field or the codec header violates wire grammar.
    Malformed,
    /// The native decoder failed, retaining its original reason.
    DecodeFailed(FrameDecoderError),
    /// The compressed input continued after the frame.
    TrailingCompressedBytes,
    /// The plain payload has a different length from the declaration.
    DecodedLength,
    /// The decoded bytes have a different digest from the declaration.
    PayloadDigest,
    /// A `stored_reference` names no eligible, verified direct frame earlier
    /// in its segment.
    ReferenceTarget,
}

/// Payload check state, retaining decoded bytes only on verification.
#[derive(Debug)]
pub enum PayloadState<'a> {
    /// Capacity, length and digest checks succeeded.
    Verified(Cow<'a, [u8]>),
    /// A payload check failed.
    Damaged(PayloadDamage),
    /// Capacity or the codec prevented the payload check.
    Unchecked(PayloadRefusal),
}

/// Independent stored and decoded checks for an envelope.
#[derive(Debug)]
#[non_exhaustive]
pub struct PayloadCheck<'a> {
    /// Stored-byte check when the storage form provides one.
    pub stored: Option<StoredState>,
    /// First violation from a field needed for payload admission.
    pub malformed: Option<WireError>,
    /// The reader's payload result before interpreting content.
    pub state: PayloadState<'a>,
}

/// A host resource refusal preparing the bounded decoder output.
#[derive(Debug)]
#[non_exhaustive]
pub enum PayloadResourceError {
    /// Caller-owned storage failed while retaining or retrieving a direct payload.
    Spool(std::io::Error),
    /// The next direct payload would exceed the spool address space.
    SpoolLength,
    /// The declared length exceeds the host address space.
    AddressSpace(u64),
    /// The host allocator refused the bounded output buffer.
    Reserve(TryReserveError),
}

impl fmt::Display for PayloadResourceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SpoolLength => {
                f.write_str("GTS direct payload offsets exceed the spool address space")
            }
            Self::Spool(cause) => write!(f, "GTS direct payload spool failed ({cause})"),
            Self::AddressSpace(length) => write!(
                f,
                "GTS v2 decoded length {length} exceeds the host address space"
            ),
            Self::Reserve(cause) => write!(f, "could not reserve GTS v2 decoder output ({cause})"),
        }
    }
}

impl std::error::Error for PayloadResourceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Spool(cause) => Some(cause),
            Self::AddressSpace(_) | Self::SpoolLength => None,
            Self::Reserve(cause) => Some(cause),
        }
    }
}

impl thin_rust_error::StructuredError for PayloadResourceError {
    thin_rust_error::error_visit! {
        SpoolLength => "gts-v2-payload-spool-length" {},
        Spool(cause) => "gts-v2-payload-spool" { "cause" => Cause(cause) },
        AddressSpace(length) => "gts-v2-payload-address-space" { "length" => ByteCount(u128::from(*length)) },
        Reserve(cause) => "gts-v2-payload-reservation" { "cause" => Cause(cause) },
    }
}

#[derive(Clone, Copy)]
enum Storage<'a> {
    Plain,
    Compressed {
        codec: NonZeroU64,
        check: &'a [u8; STORED_CHECK_LENGTH],
    },
    /// `stored_reference`: the ordinary position of the target in this segment.
    Reference(u64),
    Unknown(u64),
}

#[derive(Clone, Copy)]
pub(super) struct PayloadWire<'a> {
    fields: Result<DecodedFields<'a>, WireError>,
    stored: Option<(NonZeroU64, &'a [u8; STORED_CHECK_LENGTH], &'a [u8])>,
    forbidden: Option<WireError>,
    registry: NonZeroU64,
    pub(super) link: Option<super::LinkState>,
}

impl PayloadWire<'_> {
    /// Charge and verify the bytes before an adjacent frame is settled.
    /// Its delivery can advance the term base or summary interval.
    pub(super) const fn before_prefix(mut self) -> Self {
        self.link = None;
        self
    }

    pub(super) fn compressed_length(&self) -> Option<u64> {
        self.fields.as_ref().ok().and_then(|fields| {
            matches!(fields.storage, Storage::Compressed { .. }).then_some(fields.length)
        })
    }

    /// The decoded length a range read charges before decoding: that of a
    /// `stored_compressed` or `stored_reference` payload.
    pub(super) fn charged_decoded_length(&self) -> Option<u64> {
        self.fields.as_ref().ok().and_then(|fields| {
            matches!(
                fields.storage,
                Storage::Compressed { .. } | Storage::Reference(_)
            )
            .then_some(fields.length)
        })
    }

    /// The target position of a well-formed `stored_reference`.
    pub(super) fn reference_position(&self) -> Option<u64> {
        match self.fields {
            Ok(DecodedFields {
                storage: Storage::Reference(position),
                ..
            }) if self.forbidden.is_none() => Some(position),
            _ => None,
        }
    }

    pub(super) fn stored_check(&self) -> Option<StoredState> {
        self.stored
            .map(|(codec, check, payload)| check_stored(codec, check, payload))
    }
}

#[derive(Clone, Copy)]
struct DecodedFields<'a> {
    length: u64,
    digest: &'a [u8; DIGEST_LENGTH],
    storage: Storage<'a>,
    payload: StoredBody<'a>,
}

#[derive(Clone, Copy)]
struct StoredBody<'a> {
    bytes: &'a [u8],
    length: u64,
}

impl PayloadWire<'_> {
    pub(super) fn grammar_error(&self) -> Option<WireError> {
        self.forbidden
            .or_else(|| self.fields.as_ref().err().copied())
    }
}

impl<'a> FrameEnvelope<'a> {
    pub(super) fn check_range_storage(&self, registry: NonZeroU64) -> Result<(), WireError> {
        let mut fields = self.read_field(FrameField::Storage);
        let storage = read_storage(&mut fields, registry, None, false)?;
        fields.finish()?;
        if self.read_field(FrameField::DecodedLength).uint() == Ok(0)
            && matches!(storage, Storage::Compressed { .. })
        {
            return Err(WireError::new(
                MalformedReason::ForbiddenCombination,
                self.start(FrameField::Storage),
            ));
        }
        Ok(())
    }

    pub(super) fn payload_wire(&self, registry: NonZeroU64) -> PayloadWire<'a> {
        self.payload_wire_with(registry, self.stored_body(), false)
    }

    /// The payload fields as a reader of registry version one judges them
    /// for the framing test: every storage tag above 2 is an unknown tag of
    /// closed values, and no rule of a later version applies.
    pub(super) fn framing_payload_wire(&self, registry: NonZeroU64) -> PayloadWire<'a> {
        self.payload_wire_with(registry, self.stored_body(), true)
    }

    pub(super) fn stored_payload_length(&self) -> Option<u64> {
        self.stored_body().ok().map(|payload| payload.length)
    }

    fn stored_body(&self) -> Result<StoredBody<'a>, WireError> {
        let Some(encoded_length) = self.elided_payload_length() else {
            return self
                .read_field(FrameField::Payload)
                .bytes()
                .map(|bytes| StoredBody {
                    bytes,
                    length: bytes.len() as u64,
                });
        };
        let mut field = self.read_field(FrameField::Payload);
        let offset = field.offset();
        let retained = field.remaining().len();
        field.argument(head::BYTES).and_then(|length| {
            let width = (retained - field.remaining().len()) as u64;
            if width.checked_add(length) == Some(encoded_length) {
                Ok(StoredBody { bytes: &[], length })
            } else {
                Err(WireError::new(MalformedReason::WrongLength, offset))
            }
        })
    }

    fn payload_wire_with(
        &self,
        registry: NonZeroU64,
        payload: Result<StoredBody<'a>, WireError>,
        framing: bool,
    ) -> PayloadWire<'a> {
        let length = self.read_field(FrameField::DecodedLength).uint();
        let digest = self
            .read_field(FrameField::PayloadDigest)
            .fixed_bytes::<DIGEST_LENGTH>();
        let storage = read_storage(
            &mut self.read_field(FrameField::Storage),
            registry,
            self.storage_shape(),
            framing,
        );
        let forbidden_at =
            |field| WireError::new(MalformedReason::ForbiddenCombination, self.start(field));
        let forbidden = match (length, digest.is_ok(), storage.as_ref()) {
            (Ok(0), true, Ok(Storage::Compressed { .. })) => {
                Some(forbidden_at(FrameField::Storage))
            }
            (Ok(length), true, Ok(Storage::Reference(_))) => {
                let eligible = self
                    .read_field(FrameField::FrameType)
                    .uint()
                    .is_ok_and(stored_reference::eligible_type);
                if !eligible || length == 0 {
                    Some(forbidden_at(FrameField::Storage))
                } else if matches!(payload, Ok(StoredBody { length: 1.., .. })) {
                    Some(forbidden_at(FrameField::Payload))
                } else {
                    None
                }
            }
            _ => None,
        };
        let stored =
            storage
                .as_ref()
                .ok()
                .zip(payload.as_ref().ok())
                .and_then(|(storage, payload)| {
                    if let Storage::Compressed { codec, check } = *storage
                        && payload.bytes.len() as u64 == payload.length
                    {
                        Some((codec, check, payload.bytes))
                    } else {
                        None
                    }
                });
        let fields = match (length, digest, storage, payload) {
            (Ok(length), Ok(digest), Ok(storage), Ok(payload)) => Ok(DecodedFields {
                length,
                digest,
                storage,
                payload,
            }),
            (Err(error), ..)
            | (_, Err(error), ..)
            | (_, _, Err(error), _)
            | (_, _, _, Err(error)) => Err(error),
        };
        PayloadWire {
            fields,
            stored,
            forbidden,
            registry,
            link: Some(super::LinkState::Linked),
        }
    }

    /// The payload check with no earlier frames of the segment in view: a
    /// `stored_reference` resolves to no target.
    pub(super) fn check_payload(
        &self,
        wire: PayloadWire<'a>,
        budget: &mut PayloadBudget,
    ) -> Result<PayloadCheck<'a>, PayloadResourceError> {
        self.check_payload_with(wire, budget, &NoTargets)
    }

    pub(super) fn check_payload_with(
        &self,
        wire: PayloadWire<'a>,
        budget: &mut PayloadBudget,
        targets: &dyn ReferenceTargets,
    ) -> Result<PayloadCheck<'a>, PayloadResourceError> {
        let stored = wire.stored_check();
        self.check_decoded_payload(wire, stored, budget, targets)
    }

    pub(super) fn check_decoded_payload(
        &self,
        wire: PayloadWire<'a>,
        stored: Option<StoredState>,
        budget: &mut PayloadBudget,
        targets: &dyn ReferenceTargets,
    ) -> Result<PayloadCheck<'a>, PayloadResourceError> {
        let mut malformed = wire.grammar_error();
        if wire.forbidden.is_some()
            && matches!(
                wire.fields,
                Ok(DecodedFields {
                    storage: Storage::Reference(_),
                    ..
                })
            )
        {
            // P1-40b: an ineligible reference is damaged at step 0.
            return Ok(PayloadCheck {
                stored,
                malformed,
                state: PayloadState::Damaged(PayloadDamage::Malformed),
            });
        }
        let Ok(DecodedFields {
            length: decoded,
            digest,
            storage,
            payload,
        }) = wire.fields
        else {
            return Ok(PayloadCheck {
                stored,
                malformed,
                state: PayloadState::Damaged(PayloadDamage::Malformed),
            });
        };
        let lengths = [
            payload.length,
            self.field_length(FrameField::Content),
            self.field_length(FrameField::Signatures),
        ];
        let state = match budget.admit_frame(lengths, decoded) {
            Err(refusal) => PayloadState::Unchecked(refusal),
            Ok(charge) => {
                debug_assert_eq!(payload.bytes.len() as u64, payload.length);
                let payload = payload.bytes;
                let state = match storage {
                    _ if self.field(FrameField::FrameType) == [super::FrameType::Sealed as u8] => {
                        check_plain(decoded, digest, payload)
                    }
                    Storage::Plain => check_plain(decoded, digest, payload),
                    Storage::Reference(position) => {
                        let kind = self.read_field(FrameField::FrameType).uint().unwrap_or(0);
                        #[cfg(test)]
                        REFERENCE_LOOKUPS.set(REFERENCE_LOOKUPS.get() + 1);
                        follow_stored_reference(
                            targets.lookup(position, kind),
                            position,
                            decoded,
                            digest,
                        )?
                    }
                    Storage::Unknown(tag) => {
                        PayloadState::Unchecked(PayloadRefusal::UnknownStorage(tag))
                    }
                    Storage::Compressed { codec, .. } if codec.get() != ZSTD => {
                        PayloadState::Unchecked(PayloadRefusal::UnknownCodec(codec.get()))
                    }
                    Storage::Compressed { .. } => {
                        if matches_zstd_header(decoded, payload) {
                            decode_zstd(payload, decoded, digest)?
                        } else {
                            malformed.get_or_insert_with(|| {
                                WireError::new(
                                    MalformedReason::CodecConstraint,
                                    self.start(FrameField::Payload),
                                )
                            });
                            PayloadState::Damaged(PayloadDamage::Malformed)
                        }
                    }
                };
                budget.charged = charge;
                self.refuse_nesting(state, wire, budget)?
            }
        };
        Ok(PayloadCheck {
            stored,
            malformed,
            state,
        })
    }
}

impl<'a> FrameEnvelope<'a> {
    // P1 §6.3a, form 2, for the stored payload of this frame.
    pub(super) fn refuse_nesting(
        &self,
        state: PayloadState<'a>,
        wire: PayloadWire<'_>,
        budget: &PayloadBudget,
    ) -> Result<PayloadState<'a>, PayloadResourceError> {
        let Ok(kind) = self.read_field(FrameField::FrameType).uint() else {
            return Ok(state);
        };
        let Some(link) = wire.link else {
            return Ok(state);
        };
        if link == super::LinkState::Broken {
            if let PayloadState::Verified(bytes) = &state
                && let Some(kind) = super::FrameType::from_registry(kind, wire.registry)
                && unlinked_depth(kind, bytes)
            {
                return Ok(PayloadState::Unchecked(PayloadRefusal::NestingDepth));
            }
            return Ok(state);
        }
        nesting_refusal(
            kind,
            self.read_field(FrameField::Content),
            state,
            wire.registry,
            budget,
        )
    }
}

/// A broken link precludes any content judgement (P3-74). The payload
/// check still measures CBOR roots, even for fixed-depth grammars.
fn unlinked_depth(kind: super::FrameType, bytes: &[u8]) -> bool {
    use super::FrameType;
    bytes.len() > super::NESTING_LIMIT
        && !matches!(
            kind,
            FrameType::Chunk
                | FrameType::Blob
                | FrameType::External
                | FrameType::Commit
                | FrameType::Parity
                | FrameType::Sealed
                | FrameType::StatePage
        )
        && nesting_refusal_at(bytes, super::NESTING_LIMIT).is_some()
}

/// P1 §6.3a, form 2, after decompression and authentication. Only
/// grammars with nested values or an extension point can reach depth
/// 1025 before a typed failure. Binary payloads have no CBOR root.
pub(super) fn nesting_refusal<'a>(
    kind: u64,
    content: Fields<'_>,
    state: PayloadState<'a>,
    registry: NonZeroU64,
    budget: &PayloadBudget,
) -> Result<PayloadState<'a>, PayloadResourceError> {
    use super::FrameType;
    let PayloadState::Verified(mut bytes) = state else {
        return Ok(state);
    };
    let Some(kind) = FrameType::from_registry(kind, registry) else {
        return Ok(PayloadState::Verified(bytes));
    };
    let nested = matches!(
        kind,
        FrameType::Bindings | FrameType::Suppress | FrameType::Snapshot
    );
    let extensible = registry.get() > REGISTRY_VERSION
        && matches!(
            kind,
            FrameType::Terms
                | FrameType::Quads
                | FrameType::ReifierBindings
                | FrameType::Annotations
                | FrameType::Recipe
                | FrameType::Pack
                | FrameType::Index
                | FrameType::StructuralIndex
                | FrameType::Summary
                | FrameType::Executable
                | FrameType::StringIndex
                | FrameType::SourceIndex
        );
    if bytes.len() > super::NESTING_LIMIT
        && (nested || extensible)
        && let Some(point) = nesting_refusal_at(&bytes, super::NESTING_LIMIT)
    {
        let prior = typed_failure_before(
            kind,
            content,
            &bytes[..point],
            bytes.len(),
            registry,
            budget,
        );
        if !matches!(prior, Ok(true)) {
            super::read::Plaintext::wipe_owned(&mut bytes);
            prior?;
            return Ok(PayloadState::Unchecked(PayloadRefusal::NestingDepth));
        }
    }
    Ok(PayloadState::Verified(bytes))
}

/// Whether no root item of `bytes` holds an item at depth `limit + 1`.
pub(super) fn within_nesting(bytes: &[u8], limit: usize) -> bool {
    nesting_refusal_at(bytes, limit).is_none()
}

/// The offset in `bytes` of the first item at depth `limit + 1`, where a
/// bounded reader refuses for nesting depth, or `None` when no root item
/// holds one.
pub(super) fn nesting_refusal_at(bytes: &[u8], limit: usize) -> Option<usize> {
    let mut consumed = 0;
    while consumed < bytes.len() {
        match Item::first_with_depth(&bytes[consumed..], limit) {
            Ok(Some(item)) => consumed += item.bytes().len(),
            Err(error) if matches!(error.kind(), DecodeErrorKind::Depth { .. }) => {
                return Some(
                    consumed.saturating_add(usize::try_from(error.offset()).unwrap_or(usize::MAX)),
                );
            }
            Ok(None) | Err(_) => return None,
        }
    }
    None
}

/// The prefix ends immediately before an item head. A decoder asking
/// for that head fails at the end of the prefix. A newer enumeration
/// value needs verified content (P2-62), so only a malformed value
/// decided within the prefix can take precedence.
fn typed_failure_before(
    kind: super::FrameType,
    mut content: Fields<'_>,
    prefix: &[u8],
    length: usize,
    registry: NonZeroU64,
    budget: &PayloadBudget,
) -> Result<bool, PayloadResourceError> {
    use super::{ContentError, FrameType};
    let failure = match kind {
        FrameType::Snapshot => super::snapshot::transport::payload_role(prefix)
            .err()
            .map(ContentError::from),
        FrameType::Terms => {
            if let Err(error) =
                super::terms::check_header_values(content, budget.next_term, registry)
            {
                return Ok(matches!(error, ContentError::Malformed(_)));
            }
            super::terms::first_payload_fault(prefix, registry)
        }
        FrameType::Index | FrameType::StructuralIndex => {
            super::forward::index::read_claims(prefix, registry, kind == FrameType::StructuralIndex)
                .err()
        }
        FrameType::Recipe | FrameType::Pack => {
            return super::read::blob::precedes_depth(kind, content, prefix, registry);
        }
        FrameType::Executable => {
            return Ok(matches!(
                super::working::check_descriptor(content, Fields::cut(prefix), registry),
                Err(super::working::Working::Malformed(_))
            ));
        }
        FrameType::Summary => {
            return Ok(matches!(
                super::summary::check_header(content, length, budget.summaries.clone())
                    .and_then(|_| super::summary::entries(prefix, registry)),
                Err(super::working::Working::Malformed(_))
            ));
        }
        FrameType::StringIndex | FrameType::SourceIndex => {
            // These payloads have fixed depth. Only an unknown value in
            // the content record can prevent the shallow grammar error.
            let mut shape = super::frame::ContentShape::of_kind(kind, content.offset());
            let value = shape
                .feed(content.remaining())
                .and_then(|()| shape.finish_valued());
            return Ok(!matches!(value, Ok(Some(refusal)) if refusal.above));
        }
        FrameType::Bindings | FrameType::Suppress => {
            let Ok(count) = content.record(1).and_then(|()| content.uint()) else {
                return Ok(true);
            };
            if kind == FrameType::Bindings {
                super::references::decode_bindings(prefix, count, registry).err()
            } else {
                super::references::decode_suppressions(prefix, count, registry).err()
            }
        }
        _ => match super::RowHeader::read_verified(kind, content, registry) {
            Some(Ok(header)) => header.decode(prefix).err(),
            Some(Err(ContentError::Malformed(_))) => return Ok(true),
            _ => None,
        },
    };
    match failure {
        Some(ContentError::Malformed(error)) => Ok(error.offset < prefix.len()),
        Some(ContentError::Resource(error)) => Err(PayloadResourceError::Reserve(error)),
        _ => Ok(false),
    }
}

fn read_storage<'a>(
    fields: &mut Fields<'a>,
    registry: NonZeroU64,
    closed: Option<Result<(), WireError>>,
    framing: bool,
) -> Result<Storage<'a>, WireError> {
    let reader = if framing {
        VERSION_ONE
    } else {
        REGISTRY_VERSION
    };
    let offset = fields.offset();
    let count = fields.array()?;
    let wrong_length = WireError::new(MalformedReason::WrongLength, offset);
    if count == 0 {
        return Err(wrong_length);
    }
    let tag_offset = fields.offset();
    match fields.uint()? {
        1 if count == 1 => Ok(Storage::Plain),
        2 if count == 3 => Ok(Storage::Compressed {
            codec: fields.registry_value_as(registry, ZSTD, reader)?,
            check: fields.fixed_bytes()?,
        }),
        1 | 2 => Err(wrong_length),
        3 if !framing => {
            if !stored_reference::registry_allows(registry) {
                // P1-40b: a known tag in a segment declaring an earlier registry.
                return Err(WireError::new(
                    MalformedReason::ForbiddenCombination,
                    offset,
                ));
            }
            if count != 2 {
                return Err(wrong_length);
            }
            Ok(Storage::Reference(fields.uint()?))
        }
        tag if tag != 0 && registry.get() > reader => {
            if let Some(closed) = closed {
                closed?;
            } else {
                for _ in 1..count {
                    fields.closed_value()?;
                }
            }
            Ok(Storage::Unknown(tag))
        }
        _ => Err(WireError::new(
            MalformedReason::UnregisteredValue,
            tag_offset,
        )),
    }
}

/// P1-40c step 4 for a charged `stored_reference`: steps 5 and 6 judge the
/// target's verified bytes against this frame's own length and digest. The
/// verified bytes are copied so the referring frame owns its decoded payload.
fn follow_stored_reference<'a>(
    target: TargetLookup<'_>,
    position: u64,
    length: u64,
    digest: &[u8; DIGEST_LENGTH],
) -> Result<PayloadState<'a>, PayloadResourceError> {
    let bytes = match target {
        TargetLookup::Failed => return Ok(PayloadState::Damaged(PayloadDamage::ReferenceTarget)),
        TargetLookup::Unchecked(refusal) => {
            return Ok(PayloadState::Unchecked(PayloadRefusal::Inherited {
                position,
                unknown_codec: refusal.is_unknown_codec(),
            }));
        }
        TargetLookup::Spooled {
            spool,
            offset,
            length: size,
        } => {
            if size as u64 != length {
                return Ok(PayloadState::Damaged(PayloadDamage::DecodedLength));
            }
            let mut bytes = Vec::new();
            bytes
                .try_reserve_exact(size)
                .map_err(PayloadResourceError::Reserve)?;
            bytes.resize(size, 0);
            spool
                .read(offset, &mut bytes)
                .map_err(PayloadResourceError::Spool)?;
            return Ok(check_digest(Cow::Owned(bytes), digest));
        }
        TargetLookup::Verified(bytes) => bytes,
    };
    Ok(match check_plain(length, digest, bytes) {
        PayloadState::Verified(_) => {
            PayloadState::Verified(Cow::Owned(stored_reference::copy(bytes)?))
        }
        PayloadState::Damaged(damage) => PayloadState::Damaged(damage),
        PayloadState::Unchecked(refusal) => PayloadState::Unchecked(refusal),
    })
}

fn check_stored(
    codec: NonZeroU64,
    expected: &[u8; STORED_CHECK_LENGTH],
    payload: &[u8],
) -> StoredState {
    if &stored_digest(codec, payload) == expected {
        StoredState::Matches
    } else {
        StoredState::Mismatch
    }
}

pub(super) fn stored_digest(codec: NonZeroU64, payload: &[u8]) -> [u8; STORED_CHECK_LENGTH] {
    let mut hasher = stored_hasher(codec);
    hasher.update(payload);
    let digest = hasher.finalize();
    core::array::from_fn(|index| digest.as_bytes()[index])
}

pub(super) fn stored_hasher(codec: NonZeroU64) -> Hasher {
    let mut hasher = Hasher::new_derive_key("gts2 stored");
    hasher.update(&[0x81]);
    head::with_encoded_head(head::UNSIGNED, codec.get(), |head| {
        hasher.update(head);
    });
    hasher
}

pub(super) fn compressed_check_field(
    bytes: &[u8],
) -> Option<(NonZeroU64, [u8; STORED_CHECK_LENGTH])> {
    let mut fields = Fields::new(bytes);
    if let Ok(Storage::Compressed { codec, check }) =
        read_storage(&mut fields, NonZeroU64::MAX, None, false)
        && fields.finish().is_ok()
    {
        Some((codec, *check))
    } else {
        None
    }
}

pub(super) fn check_plain<'a>(
    length: u64,
    expected: &[u8; DIGEST_LENGTH],
    payload: &'a [u8],
) -> PayloadState<'a> {
    if payload.len() as u64 == length {
        check_digest(Cow::Borrowed(payload), expected)
    } else {
        PayloadState::Damaged(PayloadDamage::DecodedLength)
    }
}

fn check_digest<'a>(
    mut decoded: Cow<'a, [u8]>,
    expected: &[u8; DIGEST_LENGTH],
) -> PayloadState<'a> {
    if payload_digest(&decoded) == *expected {
        PayloadState::Verified(decoded)
    } else {
        super::read::Plaintext::wipe_owned(&mut decoded);
        PayloadState::Damaged(PayloadDamage::PayloadDigest)
    }
}

pub(super) fn payload_digest(bytes: &[u8]) -> [u8; DIGEST_LENGTH] {
    payload_digest_parts(core::iter::once(bytes))
}

/// The payload digest of the concatenation of `parts`, computed without
/// joining them. It equals [`payload_digest`] of the concatenated bytes.
pub(super) fn payload_digest_parts<'a>(
    parts: impl IntoIterator<Item = &'a [u8]>,
) -> [u8; DIGEST_LENGTH] {
    let mut hasher = Hasher::new_derive_key("gts2 payload");
    for part in parts {
        hasher.update(part);
    }
    *hasher.finalize().as_bytes()
}

pub(super) fn matches_zstd_header(length: u64, payload: &[u8]) -> bool {
    let Some(body) = payload.strip_prefix(&[0x28, 0xb5, 0x2f, 0xfd]) else {
        return false;
    };
    let (prefix, size, width): (&[u8], _, _) = match length {
        0 => return false,
        1..=255 => (&[0x20], length, 1),
        256..=65_791 => (&[0x60], length - 256, 2),
        65_792..=67_108_864 => (&[0xa0], length, 4),
        67_108_865..=4_294_967_294 => (&[0x80, 0x80], length, 4),
        _ => (&[0xc0, 0x80], length, 8),
    };
    body.strip_prefix(prefix)
        .is_some_and(|body| body.starts_with(&size.to_le_bytes()[..width]))
}

pub(super) fn decode_zstd<'a>(
    input: &[u8],
    length: u64,
    expected: &[u8; DIGEST_LENGTH],
) -> Result<PayloadState<'a>, PayloadResourceError> {
    Ok(match zstd_bytes(input, length)? {
        Ok(output) => check_digest(Cow::Owned(output), expected),
        Err(damage) => PayloadState::Damaged(damage),
    })
}

/// Decode a direct zstd payload of the admitted length. A caller probing
/// previously verified immutable bytes can reuse the original digest result.
pub(super) fn zstd_bytes(
    mut input: &[u8],
    length: u64,
) -> Result<Result<Vec<u8>, PayloadDamage>, PayloadResourceError> {
    #[cfg(test)]
    DECOMPRESSIONS.set(DECOMPRESSIONS.get() + 1);
    let length = usize::try_from(length).map_err(|_| PayloadResourceError::AddressSpace(length))?;
    let mut decoded = super::read::Plaintext(Vec::new());
    let output = &mut decoded.0;
    output
        .try_reserve_exact(length)
        .map_err(PayloadResourceError::Reserve)?;
    output.resize(length, 0);
    Ok(match FrameDecoder::new().decode_frame(&mut input, output) {
        Ok(_) if !input.is_empty() => Err(PayloadDamage::TrailingCompressedBytes),
        Ok(produced) if produced == length => Ok(std::mem::take(output)),
        Ok(produced) => Err(PayloadDamage::DecodeFailed(
            FrameDecoderError::FrameContentSizeMismatch {
                declared: length as u64,
                produced: produced as u64,
            },
        )),
        Err(cause) => Err(PayloadDamage::DecodeFailed(cause)),
    })
}
