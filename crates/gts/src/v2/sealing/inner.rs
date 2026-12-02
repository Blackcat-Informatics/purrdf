// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Deterministic P8 inner records and their independently admitted decoded payload.

use crate::v2::{
    FrameType, MalformedReason, PayloadBudget, PayloadRefusal, PayloadState, ReadFailure,
    SegmentCheckError, WireError,
};
use crate::v2::{fields::Fields, frame::check_content_shape, payload};
use purrdf_lex::cbor::head;
use std::{
    borrow::Cow,
    io::{self, Write},
    num::NonZeroU64,
};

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
    fn shape(self, content: &[u8]) -> Result<(), WireError> {
        if let Some(kind) = self.frame() {
            check_content_shape(u64::from(kind as u8), Fields::new(content))
        } else {
            let mut f = Fields::new(content);
            f.record(2)?;
            f.uint()?;
            f.uint()?;
            f.finish()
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
    pub(in crate::v2) fn write(self, out: &mut impl Write) -> io::Result<()> {
        if self.kind == InnerKind::External && !self.payload.is_empty() {
            return Err(io::Error::other(WireError::new(
                MalformedReason::ForbiddenCombination,
                0,
            )));
        }
        self.kind.shape(self.content).map_err(io::Error::other)?;
        out.write_all(&[0x86, self.kind as u8])?;
        out.write_all(self.content)?;
        head::write_head(out, head::UNSIGNED, self.payload.len() as u64)?;
        head::write_bytes(out, &payload::payload_digest(self.payload))?;
        out.write_all(&[0x81, 1])?;
        head::write_bytes(out, self.payload)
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
    /// Validate one authenticated padded plaintext through P8 step nine.
    ///
    /// # Errors
    /// Returns an inner grammar, padding, codec, integrity or resource refusal.
    pub(in crate::v2) fn decode(
        plain: &'a [u8],
        registry: NonZeroU64,
        budget: &mut PayloadBudget,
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
        f.closed_value()?;
        let content = &plain[start..f.offset()];
        if let Some(kind) = kind {
            kind.shape(content)?;
        }
        let length = f.uint()?;
        let length_end = f.offset();
        let digest = f.fixed_bytes()?;
        let at = f.offset();
        let count = f.array()?;
        let storage = f.uint()?;
        let codec = match (storage, count) {
            (1, 1) => None,
            (2, 2) => {
                let at = f.offset();
                let codec = f.positive(MalformedReason::UnregisteredValue)?.get();
                if registry.get() <= 2 && codec != 1 {
                    return Err(WireError::new(MalformedReason::UnregisteredValue, at).into());
                }
                Some(codec)
            }
            (1 | 2, _) => return Err(WireError::new(MalformedReason::WrongLength, at).into()),
            (0, _) => return Err(WireError::new(MalformedReason::UnregisteredValue, at).into()),
            (_, _) if registry.get() > 2 && count != 0 => {
                for _ in 1..count {
                    f.closed_value()?;
                }
                Some(0)
            }
            _ => return Err(WireError::new(MalformedReason::UnregisteredValue, at).into()),
        };
        let body = f.bytes()?;
        let n = f.offset();
        if super::cipher::padded_size(n).ok() != Some(plain.len())
            || f.remaining().iter().any(|b| *b != 0)
        {
            return Err(WireError::new(MalformedReason::Padding, n).into());
        }
        if kind == Some(InnerKind::External) && length != 0 {
            return Err(WireError::new(MalformedReason::ForbiddenCombination, length_end).into());
        }
        budget
            .charge_inner(length)
            .map_err(ReadFailure::PayloadRefusal)?;
        let data = match codec {
            None => payload::check_plain(length, digest, body),
            Some(1) if payload::matches_zstd_header(length, body) => {
                payload::decode_zstd(body, length, digest)
                    .map_err(|e| ReadFailure::Segment(SegmentCheckError::Payload(e)))?
            }
            Some(1) => return Err(WireError::new(MalformedReason::CodecConstraint, at).into()),
            Some(codec) => {
                return Err(ReadFailure::PayloadRefusal(PayloadRefusal::UnknownCodec(
                    codec,
                )));
            }
        };
        let payload = match data {
            PayloadState::Verified(data) => data,
            PayloadState::Damaged(cause) => return Err(ReadFailure::PayloadDamage(cause)),
            PayloadState::Unchecked(cause) => return Err(ReadFailure::PayloadRefusal(cause)),
        };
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

purrdf_hash::debug_non_exhaustive!(InnerFrame<'_> {});
purrdf_hash::debug_non_exhaustive!(OpenedInner<'_> {});
