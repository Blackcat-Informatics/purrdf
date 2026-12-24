// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use purrdf_lex::cbor::head;

use super::{FrameType, MalformedReason, WireError};
use crate::v2::fields::{Fields, OptionShape, wire_head_width};
use crate::v2::{BLAKE3_256, DIGEST_LENGTH};

#[derive(Clone, Copy, Debug)]
enum Field {
    Record(u64),
    Uint,
    Digest,
    ExternalAlgorithm,
    /// The algorithm of a qualified name whose values the registry assigns:
    /// the value zero and a value above the assignments are judged as an
    /// enumeration.
    NamedAlgorithm,
    ExternalDigest,
    Runs,
    Media,
    MediaTag,
    Text,
    /// A registered enumeration value from one through the greatest value
    /// the registry assigns.
    Enum(u64),
    /// The array head of an `option(uint)`.
    OptionUint,
    /// The tag of an `option(uint)`.
    OptionUintTag,
}

use Field::{
    Digest, Enum, ExternalAlgorithm, ExternalDigest, Media, MediaTag, NamedAlgorithm, OptionUint,
    OptionUintTag, Record, Runs, Text, Uint,
};

const RUN: &[Field] = &[Record(2), Uint, Uint];

/// The greatest `string_index_scheme` registry version three assigns.
const STRING_INDEX_SCHEMES: u64 = 1;
/// The greatest `summary_law` registry version three assigns.
const SUMMARY_LAWS: u64 = 2;
/// The greatest `source_index_family` registry version three assigns.
const SOURCE_INDEX_FAMILIES: u64 = 6;
/// The greatest `source_index_revision` registry version three assigns.
const SOURCE_INDEX_REVISIONS: u64 = 1;

/// An enumeration value of a content record that the registry does not
/// assign. The record stays well typed: a reader judges the value by the
/// registry of the segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::v2) struct ValueRefusal {
    /// Offset of the value in the frame.
    pub(in crate::v2) offset: usize,
    /// Whether the value lies above the registry's assignments, and so may be
    /// assigned by a later registry, and not zero, which no registry assigns.
    pub(in crate::v2) above: bool,
}

/// Registry content grammar, independent of how the caller supplies the bytes.
#[derive(Debug)]
pub(in crate::v2) struct ContentShape {
    fields: &'static [Field],
    runs: u64,
    run_fields: &'static [Field],
    closed: u128,
    option: (usize, u64),
    pending: Option<Field>,
    value: Option<ValueRefusal>,
    external_algorithm: u64,
    offset: usize,
    token_offset: usize,
    token: [u8; 9],
    token_len: usize,
    body: u64,
    text: bool,
    utf8_tail: [u8; 4],
    utf8_len: usize,
}

impl ContentShape {
    pub(in crate::v2) const fn new(frame_type: u64, offset: usize) -> Self {
        Self::fields(FrameType::from_code(frame_type), offset)
    }

    /// The grammar of a frame's content as a reader of registry version one
    /// types it: the types 1 to 16 have their own, and any other type holds a
    /// closed value.
    pub(in crate::v2) const fn version_one(frame_type: u64, offset: usize) -> Self {
        Self::fields(
            if frame_type <= 16 {
                FrameType::from_code(frame_type)
            } else {
                None
            },
            offset,
        )
    }

    /// The grammar of a type the segment's registry resolved, such as a
    /// registry three `structural_index`, which [`Self::new`] cannot name.
    pub(in crate::v2) const fn of_kind(kind: FrameType, offset: usize) -> Self {
        Self::fields(Some(kind), offset)
    }

    pub(in crate::v2) const fn closed(offset: usize) -> Self {
        Self::fields(None, offset)
    }

    const fn fields(frame_type: Option<FrameType>, offset: usize) -> Self {
        let fields: &[Field] = match frame_type {
            None => &[],
            Some(FrameType::Snapshot | FrameType::Certification) => &[Record(0)],
            Some(FrameType::Summary) => &[Record(2), Uint, Uint],
            Some(FrameType::StatePage) => &[
                Record(6),
                Uint,
                Digest,
                Record(2),
                Record(2),
                ExternalAlgorithm,
                ExternalDigest,
                Uint,
                Uint,
                Uint,
                Uint,
            ],
            Some(FrameType::Executable) => &[Record(1), Uint],
            Some(FrameType::StringIndex) => &[
                Record(6),
                Uint,
                OptionUint,
                OptionUintTag,
                Record(2),
                NamedAlgorithm,
                ExternalDigest,
                Uint,
                Enum(STRING_INDEX_SCHEMES),
                Enum(SUMMARY_LAWS),
            ],
            Some(FrameType::SourceIndex) => &[
                Record(5),
                Enum(SOURCE_INDEX_FAMILIES),
                Enum(SOURCE_INDEX_REVISIONS),
                Enum(SUMMARY_LAWS),
                Uint,
                Uint,
            ],
            Some(FrameType::Terms) => &[Record(4), Uint, Runs, Uint, Uint],
            Some(
                FrameType::Quads
                | FrameType::ReifierBindings
                | FrameType::Annotations
                | FrameType::Keys
                | FrameType::Pack,
            ) => &[Record(2), Uint, Uint],
            Some(FrameType::EmptyGraphs | FrameType::Bindings | FrameType::Suppress) => {
                &[Record(1), Uint]
            }
            Some(FrameType::Chunk) => &[Record(1), Digest],
            Some(FrameType::Blob) => &[Record(2), Digest, Media, MediaTag],
            Some(FrameType::Recipe) => &[Record(4), Digest, Uint, Media, MediaTag, Uint],
            Some(FrameType::Value) => &[Record(3), Digest, Uint, Uint],
            Some(FrameType::External) => &[
                Record(3),
                Record(2),
                ExternalAlgorithm,
                ExternalDigest,
                Uint,
                Media,
                MediaTag,
            ],
            Some(FrameType::Commit | FrameType::Index | FrameType::StructuralIndex) => {
                &[Record(2), Uint, Digest]
            }
            Some(FrameType::Sealed) => &[Record(3), Uint, Uint, Digest],
            Some(FrameType::Parity) => &[Record(5), Uint, Uint, Uint, Digest, Digest],
        };
        Self {
            fields,
            runs: 0,
            run_fields: &[],
            closed: if frame_type.is_none() { 1 } else { 0 },
            option: (0, 0),
            pending: None,
            value: None,
            external_algorithm: 0,
            offset,
            token_offset: offset,
            token: [0; 9],
            token_len: 0,
            body: 0,
            text: false,
            utf8_tail: [0; 4],
            utf8_len: 0,
        }
    }

    pub(in crate::v2) fn feed(&mut self, bytes: &[u8]) -> Result<(), WireError> {
        self.feed_bytes(bytes, false).map(|_| ())
    }

    /// Consume exactly the typed content record at the start of an inner frame field.
    /// The prefix of the record of a type the segment's registry resolved.
    pub(in crate::v2) fn read_prefix(
        kind: FrameType,
        fields: &mut Fields<'_>,
    ) -> Result<(), WireError> {
        let mut shape = Self::of_kind(kind, fields.offset());
        let rest = shape.feed_bytes(fields.remaining(), true)?;
        let end = shape.offset;
        shape.finish()?;
        *fields = Fields::at(rest, end);
        Ok(())
    }

    fn fields_done(&self) -> bool {
        self.closed == 0 && self.runs == 0 && self.pending.is_none() && self.fields.is_empty()
    }

    fn feed_bytes<'a>(&mut self, mut bytes: &'a [u8], prefix: bool) -> Result<&'a [u8], WireError> {
        while !bytes.is_empty() {
            if self.body != 0 {
                let taken = self.body.min(bytes.len() as u64) as usize;
                let (body, rest) = bytes.split_at(taken);
                self.body -= taken as u64;
                if self.text {
                    self.check_text(body)?;
                }
                self.offset = self.offset.saturating_add(taken);
                bytes = rest;
                continue;
            }
            if self.token_len == 0 {
                if prefix && self.fields_done() {
                    break;
                }
                self.token_offset = self.offset;
                self.token[0] = bytes[0];
                self.token_len = 1;
                self.offset = self.offset.saturating_add(1);
                bytes = &bytes[1..];
            }
            let width = wire_head_width(self.token[0]);
            let taken = (width - self.token_len).min(bytes.len());
            let end = self.token_len + taken;
            self.token[self.token_len..end].copy_from_slice(&bytes[..taken]);
            self.token_len = end;
            self.offset = self.offset.saturating_add(taken);
            bytes = &bytes[taken..];
            if end == width {
                self.token_len = 0;
                self.check_token(width)?;
            }
        }
        Ok(bytes)
    }

    pub(in crate::v2) fn finish(self) -> Result<(), WireError> {
        self.finish_valued().map(drop)
    }

    /// Finish the record and name the first enumeration value outside the
    /// registry's assignments. Such a value leaves the record well typed.
    pub(in crate::v2) fn finish_valued(self) -> Result<Option<ValueRefusal>, WireError> {
        if self.body != 0 || self.token_len != 0 {
            return Err(WireError::new(
                MalformedReason::WrongLength,
                self.token_offset,
            ));
        }
        if !self.fields_done() {
            return Err(WireError::new(MalformedReason::WrongLength, self.offset));
        }
        Ok(self.value)
    }

    fn next_field(&mut self) -> Option<Field> {
        if self.runs != 0 {
            let (&field, rest) = self.run_fields.split_first()?;
            self.run_fields = rest;
            if rest.is_empty() {
                self.runs -= 1;
                self.run_fields = RUN;
            }
            return Some(field);
        }
        if let Some(field) = self.pending.take() {
            return Some(field);
        }
        let (&field, rest) = self.fields.split_first()?;
        self.fields = rest;
        Some(field)
    }

    fn check_token(&mut self, width: usize) -> Result<(), WireError> {
        let offset = self.token_offset;
        let wrong_type = WireError::new(MalformedReason::WrongType, offset);
        let wrong_length = WireError::new(MalformedReason::WrongLength, offset);
        let field = if self.closed == 0 {
            Some(self.next_field().ok_or(wrong_length)?)
        } else {
            self.closed -= 1;
            None
        };
        if field.is_none() && matches!(self.token[0], 0xf4 | 0xf5) {
            return Ok(());
        }
        let (major, argument) = Fields::new(&self.token[..width])
            .typed_argument()
            .map_err(|cause| WireError::new(cause.reason, offset))?;
        let array = head::ARRAY;
        let uint = head::UNSIGNED;
        match field {
            Some(Record(count)) if major == array => {
                if count != argument {
                    return Err(wrong_length);
                }
            }
            Some(Uint) if major == uint => {}
            Some(Digest | ExternalDigest) if major == head::BYTES => {
                if (matches!(field, Some(Digest)) || self.external_algorithm == BLAKE3_256)
                    && argument != DIGEST_LENGTH as u64
                {
                    return Err(wrong_length);
                }
            }
            Some(ExternalAlgorithm) if major == uint => self.external_algorithm = argument,
            Some(NamedAlgorithm) if major == uint => {
                self.external_algorithm = argument;
                if argument != BLAKE3_256 && self.value.is_none() {
                    self.value = Some(ValueRefusal {
                        offset,
                        above: argument > BLAKE3_256,
                    });
                }
            }
            Some(Runs) if major == array => {
                self.runs = argument;
                self.run_fields = RUN;
            }
            Some(Media | OptionUint) if major == array => {
                if argument == 0 {
                    return Err(wrong_length);
                }
                self.option = (offset, argument);
            }
            Some(Enum(greatest)) if major == uint => {
                if (argument == 0 || argument > greatest) && self.value.is_none() {
                    self.value = Some(ValueRefusal {
                        offset,
                        above: argument > greatest,
                    });
                }
            }
            Some(tag @ (MediaTag | OptionUintTag)) if major == uint => {
                let (start, count) = self.option;
                match OptionShape::from_tag(count, start, argument, offset)? {
                    OptionShape::Absent => {}
                    OptionShape::Present => {
                        self.pending = Some(if matches!(tag, MediaTag) { Text } else { Uint });
                    }
                    OptionShape::Unknown { code, tag_offset } => {
                        self.value.get_or_insert(ValueRefusal {
                            offset: tag_offset,
                            above: code != 0,
                        });
                        self.closed = u128::from(count - 1);
                    }
                }
            }
            Some(Text) if major == head::TEXT => {}
            Some(_) => return Err(wrong_type),
            None => {
                if major == array {
                    self.closed += u128::from(argument);
                }
            }
        }
        if matches!(major, head::BYTES | head::TEXT) {
            self.body = argument;
            self.text = major == head::TEXT;
        }
        Ok(())
    }

    fn check_text(&mut self, mut bytes: &[u8]) -> Result<(), WireError> {
        let error = WireError::new(MalformedReason::WrongType, self.token_offset);
        if self.utf8_len != 0 {
            // Finish the code point split across feeds before checking this slice.
            let width = match self.utf8_tail[0] {
                0xc2..=0xdf => 2,
                0xe0..=0xef => 3,
                _ => 4,
            };
            let taken = (width - self.utf8_len).min(bytes.len());
            let end = self.utf8_len + taken;
            self.utf8_tail[self.utf8_len..end].copy_from_slice(&bytes[..taken]);
            if end < width && self.body != 0 {
                self.utf8_len = end;
                return Ok(());
            }
            core::str::from_utf8(&self.utf8_tail[..end]).map_err(|_| error)?;
            self.utf8_len = 0;
            bytes = &bytes[taken..];
        }
        if let Err(invalid) = core::str::from_utf8(bytes) {
            if invalid.error_len().is_some() || self.body == 0 {
                return Err(error);
            }
            let tail = &bytes[invalid.valid_up_to()..];
            self.utf8_tail[..tail.len()].copy_from_slice(tail);
            self.utf8_len = tail.len();
        }
        Ok(())
    }
}
