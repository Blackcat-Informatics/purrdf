// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use core::fmt;
use core::num::NonZeroU64;
use std::collections::TryReserveError;
use std::io::{self, Write};

use purrdf_lex::cbor::head;
pub(super) use purrdf_lex::walk::try_push as push;

use super::{DIGEST_LENGTH, MalformedReason, REGISTRY_VERSION};

pub(super) const fn wire_head_width(initial: u8) -> usize {
    match initial & 31 {
        information @ 24..=27 => 1 + (1 << (information - 24)),
        _ => 1,
    }
}

pub(super) fn copy_bytes(bytes: &[u8]) -> Result<Vec<u8>, TryReserveError> {
    let mut owned = Vec::new();
    owned.try_reserve_exact(bytes.len())?;
    owned.extend_from_slice(bytes);
    Ok(owned)
}

pub(super) fn write_uint<W: Write + ?Sized>(writer: &mut W, value: u64) -> io::Result<()> {
    head::write_head(writer, head::UNSIGNED, value)
}

pub(super) fn write_option<W: Write + ?Sized, T, E: From<io::Error>>(
    writer: &mut W,
    value: Option<T>,
    field: impl FnOnce(&mut W, T) -> Result<(), E>,
) -> Result<(), E> {
    match value {
        None => Ok(writer.write_all(&[0x81, 1])?),
        Some(value) => {
            writer.write_all(&[0x82, 2])?;
            field(writer, value)
        }
    }
}

/// The first wire grammar violation and its offset within the item.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WireError {
    /// The violated grammar rule.
    pub reason: MalformedReason,
    /// Zero-based byte offset relative to the start of the item. Forward
    /// diagnostics saturate at `usize::MAX` for larger streamed offsets.
    pub offset: usize,
}

impl WireError {
    pub(super) const fn new(reason: MalformedReason, offset: usize) -> Self {
        Self { reason, offset }
    }
}

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let reason = match self.reason {
            MalformedReason::NotDeterministic => "a non-deterministic head",
            MalformedReason::WrongType => "the wrong type",
            MalformedReason::WrongLength => "the wrong length",
            MalformedReason::OutOfRange => "an out-of-range value",
            MalformedReason::UnregisteredValue => "an unregistered value",
            MalformedReason::ForbiddenCombination => "a forbidden field combination",
            MalformedReason::CodecConstraint => "a nonconforming codec header",
            MalformedReason::UnorderedOrRepeated => "an out-of-order or repeated element",
            MalformedReason::Padding => "invalid sealed padding",
            MalformedReason::SealedOrdinal => "an incorrect sealed ordinal",
            MalformedReason::InconsistentCounts => "inconsistent counts",
        };
        write!(f, "GTS v2 byte {} has {reason}", self.offset)
    }
}

impl std::error::Error for WireError {}

impl purrdf_hash::error::StructuredError for WireError {
    fn visit<'error>(&'error self, visitor: &mut dyn purrdf_hash::error::ErrorVisitor<'error>) {
        use purrdf_hash::error::ErrorValue;
        visitor.variant("gts-v2-malformed-value");
        visitor.value(Some("reason"), ErrorValue::Code(self.reason.code()));
        visitor.value(Some("offset"), ErrorValue::ByteCount(self.offset as u128));
    }
}

impl purrdf_hash::error::StructuredError for MalformedReason {
    fn visit<'error>(&'error self, visitor: &mut dyn purrdf_hash::error::ErrorVisitor<'error>) {
        visitor.variant(self.code());
    }
}

impl MalformedReason {
    pub(super) const fn code(self) -> &'static str {
        match self {
            Self::NotDeterministic => "not_deterministic",
            Self::WrongType => "wrong_type",
            Self::WrongLength => "wrong_length",
            Self::OutOfRange => "out_of_range",
            Self::UnregisteredValue => "unregistered_value",
            Self::ForbiddenCombination => "forbidden_combination",
            Self::CodecConstraint => "codec_constraint",
            Self::UnorderedOrRepeated => "unordered_or_repeated",
            Self::Padding => "padding",
            Self::SealedOrdinal => "sealed_ordinal",
            Self::InconsistentCounts => "inconsistent_counts",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Fields<'a> {
    tail: &'a [u8],
    offset: usize,
    cut: bool,
}

pub(super) enum OptionShape {
    Absent,
    Present,
    Unknown { code: u64, tag_offset: usize },
}

impl OptionShape {
    pub(super) fn from_tag(
        length: u64,
        offset: usize,
        tag: u64,
        tag_offset: usize,
    ) -> Result<Self, WireError> {
        match tag {
            1 if length == 1 => Ok(Self::Absent),
            2 if length == 2 => Ok(Self::Present),
            1 | 2 => Err(WireError::new(MalformedReason::WrongLength, offset)),
            code => Ok(Self::Unknown { code, tag_offset }),
        }
    }
}

impl<'a> Fields<'a> {
    pub(super) const fn new(bytes: &'a [u8]) -> Self {
        Self::at(bytes, 0)
    }

    /// Read a field at its original offset in a framed item.
    pub(super) const fn at(bytes: &'a [u8], offset: usize) -> Self {
        Self {
            tail: bytes,
            offset,
            cut: false,
        }
    }

    /// Read a prefix of an item known to continue past this byte limit.
    pub(super) const fn cut(bytes: &'a [u8]) -> Self {
        Self {
            cut: true,
            ..Self::new(bytes)
        }
    }

    fn incomplete(self, offset: usize) -> WireError {
        if self.cut {
            WireError::new(
                MalformedReason::OutOfRange,
                self.offset.saturating_add(self.tail.len()),
            )
        } else {
            WireError::new(MalformedReason::WrongLength, offset)
        }
    }

    pub(super) const fn offset(&self) -> usize {
        self.offset
    }

    fn advance_to(&mut self, tail: &'a [u8]) {
        self.offset = self.offset.saturating_add(self.tail.len() - tail.len());
        self.tail = tail;
    }

    pub(super) const fn remaining(&self) -> &'a [u8] {
        self.tail
    }

    pub(super) fn argument(&mut self, expected: u8) -> Result<u64, WireError> {
        let offset = self.offset();
        let (major, argument) = self.typed_argument()?;
        if major != expected {
            return Err(WireError::new(MalformedReason::WrongType, offset));
        }
        Ok(argument)
    }

    pub(super) fn typed_argument(&mut self) -> Result<(u8, u64), WireError> {
        let offset = self.offset();
        let Some(&first) = self.tail.first() else {
            return Err(self.incomplete(offset));
        };
        let major = first >> 5;
        let information = first & 31;
        if information == 31 {
            let reason = match major {
                2..=4 => MalformedReason::NotDeterministic,
                5 => MalformedReason::WrongType,
                _ => MalformedReason::WrongLength,
            };
            return Err(WireError::new(reason, offset));
        }
        let mut rest = self.tail;
        let argument = head::read_argument(&mut rest, major).ok_or_else(|| {
            if wire_head_width(first) > self.tail.len() {
                self.incomplete(offset)
            } else {
                WireError::new(MalformedReason::WrongLength, offset)
            }
        })?;
        if major == 7 && information == 24 && argument < 32 {
            return Err(WireError::new(MalformedReason::WrongLength, offset));
        }
        if major <= head::ARRAY && self.tail.len() - rest.len() != head::head_len(argument) {
            return Err(WireError::new(MalformedReason::NotDeterministic, offset));
        }
        if major > head::ARRAY {
            return Err(WireError::new(MalformedReason::WrongType, offset));
        }
        self.advance_to(rest);
        Ok((major, argument))
    }

    pub(super) fn uint(&mut self) -> Result<u64, WireError> {
        self.argument(head::UNSIGNED)
    }

    pub(super) fn int(&mut self) -> Result<i128, WireError> {
        let offset = self.offset();
        let (major, argument) = self.typed_argument()?;
        match major {
            head::UNSIGNED => Ok(i128::from(argument)),
            1 => Ok(-1 - i128::from(argument)),
            _ => Err(WireError::new(MalformedReason::WrongType, offset)),
        }
    }

    pub(super) fn finish(self) -> Result<(), WireError> {
        if self.tail.is_empty() {
            Ok(())
        } else {
            Err(WireError::new(MalformedReason::WrongLength, self.offset()))
        }
    }

    pub(super) fn array(&mut self) -> Result<u64, WireError> {
        self.argument(head::ARRAY)
    }

    pub(super) fn boolean(&mut self) -> Result<bool, WireError> {
        let offset = self.offset();
        if let [value @ (0xf4 | 0xf5), tail @ ..] = self.tail {
            self.advance_to(tail);
            return Ok(*value == 0xf5);
        }
        // The shortest-head rule precedes the type check for majors 0–4.
        self.typed_argument()?;
        Err(WireError::new(MalformedReason::WrongType, offset))
    }

    pub(super) fn record(&mut self, fields: u64) -> Result<(), WireError> {
        let offset = self.offset();
        if self.array()? != fields {
            return Err(WireError::new(MalformedReason::WrongLength, offset));
        }
        Ok(())
    }

    pub(super) fn fixed_uint(
        &mut self,
        value: u64,
        reason: MalformedReason,
    ) -> Result<(), WireError> {
        let offset = self.offset();
        if self.uint()? != value {
            return Err(WireError::new(reason, offset));
        }
        Ok(())
    }

    pub(super) fn positive(&mut self, reason: MalformedReason) -> Result<NonZeroU64, WireError> {
        let offset = self.offset();
        NonZeroU64::new(self.uint()?).ok_or_else(|| WireError::new(reason, offset))
    }

    pub(super) fn registry_value(
        &mut self,
        registry: NonZeroU64,
        known: u64,
    ) -> Result<NonZeroU64, WireError> {
        self.registry_value_as(registry, known, REGISTRY_VERSION)
    }

    /// A value of a registry the reader of version `reader` implements, in a
    /// segment of `registry` (P1 2.7): a value other than `known` is
    /// unregistered where the segment is not above the reader, and is left to
    /// the table of 3.3 where it is.
    pub(super) fn registry_value_as(
        &mut self,
        registry: NonZeroU64,
        known: u64,
        reader: u64,
    ) -> Result<NonZeroU64, WireError> {
        let offset = self.offset();
        let value = self.positive(MalformedReason::UnregisteredValue)?;
        if registry.get() <= reader && value.get() != known {
            return Err(WireError::new(MalformedReason::UnregisteredValue, offset));
        }
        Ok(value)
    }

    pub(super) fn option<T>(
        &mut self,
        field: impl FnOnce(&mut Self) -> Result<T, WireError>,
    ) -> Result<Option<T>, WireError> {
        self.present()?.then(|| field(self)).transpose()
    }

    pub(super) fn present(&mut self) -> Result<bool, WireError> {
        match self.option_shape()? {
            OptionShape::Absent => Ok(false),
            OptionShape::Present => Ok(true),
            OptionShape::Unknown { tag_offset, .. } => Err(WireError::new(
                MalformedReason::UnregisteredValue,
                tag_offset,
            )),
        }
    }

    /// P2-62 applies to an option tag in a verified content record or payload.
    pub(super) fn content_present(
        &mut self,
        registry: NonZeroU64,
    ) -> Result<bool, super::ContentError> {
        match self.option_shape()? {
            OptionShape::Absent => Ok(false),
            OptionShape::Present => Ok(true),
            OptionShape::Unknown { code, tag_offset }
                if code != 0 && registry.get() > REGISTRY_VERSION =>
            {
                Err(super::ContentError::UnknownEnumeration {
                    code,
                    offset: tag_offset,
                })
            }
            OptionShape::Unknown { tag_offset, .. } => {
                Err(WireError::new(MalformedReason::UnregisteredValue, tag_offset).into())
            }
        }
    }

    pub(super) fn option_shape(&mut self) -> Result<OptionShape, WireError> {
        let offset = self.offset();
        let length = self.array()?;
        if length == 0 {
            return Err(WireError::new(MalformedReason::WrongLength, offset));
        }
        let tag_offset = self.offset();
        OptionShape::from_tag(length, offset, self.uint()?, tag_offset)
    }

    pub(super) fn bytes(&mut self) -> Result<&'a [u8], WireError> {
        self.string(head::BYTES)
    }

    pub(super) fn count_and_digest(&mut self) -> Result<(u64, &'a [u8; DIGEST_LENGTH]), WireError> {
        self.record(2)?;
        Ok((self.uint()?, self.fixed_bytes()?))
    }

    pub(super) fn fixed_bytes<const LENGTH: usize>(
        &mut self,
    ) -> Result<&'a [u8; LENGTH], WireError> {
        Ok(self
            .bytes_with_length(LENGTH as u64, MalformedReason::WrongLength)?
            .try_into()
            .expect("the byte string has the requested length"))
    }

    pub(super) fn bytes_with_length(
        &mut self,
        expected: u64,
        reason: MalformedReason,
    ) -> Result<&'a [u8], WireError> {
        let offset = self.offset();
        let length = self.argument(head::BYTES)?;
        if length != expected {
            return Err(WireError::new(reason, offset));
        }
        self.string_body(head::BYTES, length, offset)
    }

    pub(super) fn text(&mut self) -> Result<&'a str, WireError> {
        let offset = self.offset();
        checked_text(self.string(head::TEXT)?, offset)
    }

    fn string(&mut self, major: u8) -> Result<&'a [u8], WireError> {
        let offset = self.offset();
        let length = self.argument(major)?;
        self.string_body(major, length, offset)
    }

    fn string_body(
        &mut self,
        major: u8,
        length: u64,
        offset: usize,
    ) -> Result<&'a [u8], WireError> {
        let Some((bytes, tail)) = usize::try_from(length)
            .ok()
            .and_then(|length| self.tail.split_at_checked(length))
        else {
            if self.cut
                && major == head::TEXT
                && let Err(cause) = core::str::from_utf8(self.tail)
                && cause.error_len().is_some()
            {
                return Err(WireError::new(MalformedReason::WrongType, offset));
            }
            return Err(self.incomplete(offset));
        };
        self.advance_to(tail);
        Ok(bytes)
    }

    /// Check one structurally framed value whose position declares no type.
    pub(super) fn closed_value(&mut self) -> Result<(), WireError> {
        // Arrays are the only containers, and all children have the same
        // grammar. Counting remaining values preserves lexical order
        // without allocating a stack. Each array consumes at least one byte
        // and contributes at most u64::MAX entries.
        let mut remaining = 1_u128;
        while remaining != 0 {
            remaining -= 1;
            let offset = self.offset();
            let [first, tail @ ..] = self.tail else {
                return Err(self.incomplete(offset));
            };
            match *first >> 5 {
                major @ (0 | 1) => {
                    self.argument(major)?;
                }
                major @ (head::BYTES | head::TEXT) => {
                    let bytes = self.string(major)?;
                    if major == head::TEXT {
                        checked_text(bytes, offset)?;
                    }
                }
                head::ARRAY => {
                    remaining += u128::from(self.array()?);
                }
                _ if matches!(*first, 0xf4 | 0xf5) => self.advance_to(tail),
                _ => {
                    self.typed_argument()?;
                    return Err(WireError::new(MalformedReason::WrongType, offset));
                }
            }
        }
        Ok(())
    }

    /// Whether the next head needs bytes beyond the known prefix.
    pub(super) fn head_crosses_cut(&self) -> bool {
        self.cut
            && self
                .tail
                .first()
                .is_none_or(|&first| wire_head_width(first) > self.tail.len())
    }
}

fn checked_text(bytes: &[u8], offset: usize) -> Result<&str, WireError> {
    core::str::from_utf8(bytes).map_err(|_| WireError::new(MalformedReason::WrongType, offset))
}
