// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Deterministic P8 inner records and their independently admitted decoded payload.

use crate::v2::{
    FrameType, MalformedReason, PayloadBudget, PayloadRefusal, PayloadState, ReadFailure,
    SegmentCheckError, WireError,
};
use crate::v2::{fields::Fields, frame::ContentShape, payload};
use purrdf_lex::cbor::head;
use std::{borrow::Cow, io::Write, num::NonZeroU64};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
/// The ten inner types defined by registry 2.
pub enum InnerKind {
    /// Terms in this dictionary.
    Terms = 1,
    /// Quad rows.
    Quads = 2,
    /// Reifier bindings.
    ReifierBindings = 3,
    /// Annotations.
    Annotations = 4,
    /// Empty graph rows.
    EmptyGraphs = 5,
    /// Reference bindings.
    Bindings = 6,
    /// Suppression records.
    Suppress = 7,
    /// External object declaration.
    External = 8,
    /// Pack of private members.
    Pack = 9,
    /// Sealed index of private pack members.
    Members = 10,
}
impl InnerKind {
    pub(in crate::v2) const fn frame(self) -> Option<FrameType> {
        Some(match self {
            Self::Terms => FrameType::Terms,
            Self::Quads => FrameType::Quads,
            Self::ReifierBindings => FrameType::ReifierBindings,
            Self::Annotations => FrameType::Annotations,
            Self::EmptyGraphs => FrameType::EmptyGraphs,
            Self::Bindings => FrameType::Bindings,
            Self::Suppress => FrameType::Suppress,
            Self::External => FrameType::External,
            Self::Pack => FrameType::Pack,
            Self::Members => return None,
        })
    }
    fn parse(code: u64) -> Option<Self> {
        Some(match code {
            1 => Self::Terms,
            2 => Self::Quads,
            3 => Self::ReifierBindings,
            4 => Self::Annotations,
            5 => Self::EmptyGraphs,
            6 => Self::Bindings,
            7 => Self::Suppress,
            8 => Self::External,
            9 => Self::Pack,
            10 => Self::Members,
            _ => return None,
        })
    }
    fn read_content(self, fields: &mut Fields<'_>) -> Result<(), WireError> {
        if let Some(kind) = self.frame() {
            ContentShape::read_prefix(u64::from(kind as u8), fields)
        } else {
            fields.record(2)?;
            fields.uint()?;
            fields.uint()?;
            Ok(())
        }
    }
}

/// One clear content record and decoded payload to seal. The writer encodes plain inner storage.
#[derive(Clone, Copy)]
pub struct InnerFrame<'a> {
    /// Registered inner frame family.
    pub kind: InnerKind,
    /// Complete deterministic CBOR content field.
    pub content: &'a [u8],
    /// The inner decoded bytes.
    pub payload: &'a [u8],
}
impl InnerFrame<'_> {
    pub(in crate::v2) fn encoded_size(
        content_length: usize,
        payload_length: usize,
    ) -> Result<usize, super::SealError> {
        // Array and tag, digest bytes, and plain storage have fixed widths.
        let overhead = 2 + 34 + 2 + 2 * head::head_len(payload_length as u64);
        payload_length
            .checked_add(content_length)
            .and_then(|n| n.checked_add(overhead))
            .ok_or(super::SealError::Length)
    }

    pub(in crate::v2) fn check_size(
        content_length: usize,
        payload_length: usize,
    ) -> Result<(), super::SealError> {
        super::cipher::padded_size(Self::encoded_size(content_length, payload_length)?)?;
        Ok(())
    }

    pub(in crate::v2) fn write(self, out: &mut impl Write) -> Result<(), super::SealError> {
        let mut content = Fields::new(self.content);
        self.kind.read_content(&mut content)?;
        content.finish()?;
        if let Some(kind) = self.kind.frame() {
            crate::v2::frame::check_type_length(kind, self.payload.len() as u64, 0)?;
        }
        out.write_all(&[0x86, self.kind as u8])?;
        out.write_all(self.content)?;
        head::write_head(out, head::UNSIGNED, self.payload.len() as u64)?;
        head::write_bytes(out, &payload::payload_digest(self.payload))?;
        out.write_all(&[0x81, 1])?;
        head::write_bytes(out, self.payload)?;
        Ok(())
    }
}

/// Private content authenticated by a P8 open, with grammar, padding and inner payload verified.
pub struct OpenedInner<'a> {
    /// Registered inner type.
    pub kind: InnerKind,
    /// Original inner content field.
    pub content: &'a [u8],
    /// Authenticated decoded bytes, borrowed for plain inner storage.
    pub payload: Cow<'a, [u8]>,
}

impl<'a> OpenedInner<'a> {
    /// Validate through P8 step nine. Report a resolved inner type before step ten can refuse it.
    ///
    /// # Errors
    /// Returns an inner grammar, padding, codec, integrity or resource refusal.
    pub(in crate::v2) fn decode(
        plain: &'a [u8],
        registry: NonZeroU64,
        budget: &mut PayloadBudget,
        resolved: impl FnOnce(Option<InnerKind>),
    ) -> Result<Self, ReadFailure> {
        let mut f = Fields::new(plain);
        f.record(6)?;
        let kind_at = f.offset();
        let code = f.uint()?;
        let kind = InnerKind::parse(code);
        if kind.is_none() && (code == 0 || registry.get() <= 2) {
            return Err(WireError::new(MalformedReason::UnregisteredValue, kind_at).into());
        }
        let start = f.offset();
        if let Some(kind) = kind {
            kind.read_content(&mut f)?;
        } else {
            f.closed_value()?;
        }
        let content = &plain[start..f.offset()];
        let length_at = f.offset();
        let length = f.uint()?;
        let digest = f.fixed_bytes()?;
        let storage = read_storage(&mut f, registry)?;
        let body_at = f.offset();
        let body = f.bytes()?;
        let n = f.offset();
        if super::cipher::padded_size(n).ok() != Some(plain.len())
            || f.remaining().iter().any(|b| *b != 0)
        {
            return Err(WireError::new(MalformedReason::Padding, n).into());
        }
        if let Some(kind) = kind.and_then(InnerKind::frame) {
            crate::v2::frame::check_type_length(kind, length, length_at)?;
        }
        budget
            .charge_inner(length)
            .map_err(ReadFailure::PayloadRefusal)?;
        let data = match storage {
            InnerStorage::Plain => payload::check_plain(length, digest, body),
            InnerStorage::Compressed(payload::ZSTD)
                if payload::matches_zstd_header(length, body) =>
            {
                payload::decode_zstd(body, length, digest)
                    .map_err(|e| ReadFailure::Segment(SegmentCheckError::Payload(e)))?
            }
            InnerStorage::Compressed(payload::ZSTD) => {
                return Err(WireError::new(MalformedReason::CodecConstraint, body_at).into());
            }
            InnerStorage::Compressed(code) => {
                return Err(ReadFailure::PayloadRefusal(PayloadRefusal::UnknownCodec(
                    code,
                )));
            }
            InnerStorage::Unknown(tag) => {
                return Err(ReadFailure::PayloadRefusal(PayloadRefusal::UnknownStorage(
                    tag,
                )));
            }
        };
        let data = match kind.and_then(InnerKind::frame) {
            Some(frame) => payload::nesting_refusal(frame as u64, Fields::new(content), data),
            None => data,
        };
        let payload = match data {
            PayloadState::Verified(data) => data,
            PayloadState::Damaged(cause) => return Err(ReadFailure::PayloadDamage(cause)),
            PayloadState::Unchecked(cause) => return Err(ReadFailure::PayloadRefusal(cause)),
        };
        resolved(kind);
        let kind = kind.ok_or(ReadFailure::UnknownFrame(
            crate::v2::UnknownFrameType::Critical(18),
        ))?;
        Ok(Self {
            kind,
            content,
            payload,
        })
    }
}

enum InnerStorage {
    Plain,
    Compressed(u64),
    Unknown(u64),
}

fn read_storage(fields: &mut Fields<'_>, registry: NonZeroU64) -> Result<InnerStorage, WireError> {
    let start = fields.offset();
    let count = fields.array()?;
    let wrong_length = WireError::new(MalformedReason::WrongLength, start);
    if count == 0 {
        return Err(wrong_length);
    }
    let tag_at = fields.offset();
    match fields.uint()? {
        1 if count == 1 => Ok(InnerStorage::Plain),
        2 if count == 2 => {
            let at = fields.offset();
            let code = fields.positive(MalformedReason::UnregisteredValue)?.get();
            if code != payload::ZSTD && registry.get() <= 2 {
                return Err(WireError::new(MalformedReason::UnregisteredValue, at));
            }
            Ok(InnerStorage::Compressed(code))
        }
        1 | 2 => Err(wrong_length),
        tag if tag != 0 && registry.get() > 2 => {
            for _ in 1..count {
                fields.closed_value()?;
            }
            Ok(InnerStorage::Unknown(tag))
        }
        _ => Err(WireError::new(MalformedReason::UnregisteredValue, tag_at)),
    }
}

purrdf_hash::debug_non_exhaustive!(InnerFrame<'_> {});
purrdf_hash::debug_non_exhaustive!(OpenedInner<'_> {});

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v2::ReadCapacity;

    #[test]
    fn storage_extensions_preserve_the_wire_value_and_follow_the_grammar_and_capacity_checks() {
        let open = |storage: &[u8], version: u64, limit: u64| {
            let mut plain = vec![0x86, InnerKind::EmptyGraphs as u8, 0x81, 0, 1];
            head::write_bytes(&mut plain, &payload::payload_digest(&[0x80])).unwrap();
            plain.extend_from_slice(storage);
            head::write_bytes(&mut plain, &[0x80]).unwrap();
            plain.resize(super::super::cipher::padded_size(plain.len()).unwrap(), 0);
            let mut capacity = ReadCapacity::default().payload;
            capacity.decoded_bytes_per_read = limit;
            OpenedInner::decode(
                &plain,
                NonZeroU64::new(version).unwrap(),
                &mut PayloadBudget::new(capacity),
                |_| {},
            )
            .map(|inner| inner.payload.into_owned())
        };
        assert_eq!(open(&[0x81, 1], 2, 1).unwrap(), [0x80]);
        assert!(matches!(
            open(&[0x80], 3, 1),
            Err(ReadFailure::Wire(WireError {
                reason: MalformedReason::WrongLength,
                ..
            }))
        ));
        for storage in [&[0x82, 2, 19][..], &[0x82, 17, 0x80][..]] {
            assert!(matches!(
                open(storage, 2, 1),
                Err(ReadFailure::Wire(WireError {
                    reason: MalformedReason::UnregisteredValue,
                    ..
                }))
            ));
            assert!(matches!(
                open(storage, 3, 0),
                Err(ReadFailure::PayloadRefusal(PayloadRefusal::TotalDecoded(1)))
            ));
        }
        assert!(matches!(
            open(&[0x82, 2, 19], 3, 1),
            Err(ReadFailure::PayloadRefusal(PayloadRefusal::UnknownCodec(
                19
            )))
        ));
        assert!(matches!(
            open(&[0x82, 17, 0x80], 3, 1),
            Err(ReadFailure::PayloadRefusal(PayloadRefusal::UnknownStorage(
                17
            )))
        ));
        assert!(matches!(
            open(&[0x82, 17, 0xf6], 3, 0),
            Err(ReadFailure::Wire(WireError {
                reason: MalformedReason::WrongType,
                ..
            }))
        ));
    }

    #[test]
    fn content_shape_reports_the_earliest_typed_violation() {
        let plain = [0x86, InnerKind::Pack as u8, 0x83, 0, 0, 0x18, 0];
        let failure = OpenedInner::decode(
            &plain,
            NonZeroU64::MIN,
            &mut PayloadBudget::new(ReadCapacity::default().payload),
            |_| {},
        )
        .unwrap_err();
        assert!(matches!(
            failure,
            ReadFailure::Wire(WireError {
                reason: MalformedReason::WrongLength,
                offset: 2
            })
        ));
    }
}
