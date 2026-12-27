// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The byte codec that persists a page's seal metadata and the shared dictionary.
//!
//! [`PagePart::seal`](super::PagePart::seal) builds a page's translation and summary
//! when the page is closed. [`PagePart::encode`](super::PagePart::encode) and
//! [`GlobalDictionary::encode`] write them, and the matching `decode` functions
//! rebuild them without reading the page, which is the input
//! [`PagedDataset::from_parts`](super::PagedDataset::from_parts) needs.
//!
//! The encoding is little-endian varints and fixed 32-byte digests, so it is
//! byte-identical on every platform. Decoding refuses a structurally impossible
//! input with a typed error and never allocates from an unvalidated length: every
//! count is bounded by the bytes that remain. The codec carries no checksum; the
//! container that stores it states the integrity of its bytes.

use std::fmt;

use purrdf_iri::{IriError, IriReadError};
use purrdf_lex::allocation::{CapacitySpace, StorageError};

use crate::RdfTextDirection;
use crate::blank_label::{UNBOUND_TRIPLE_BLANK_SCOPE, allocatable_scope};
use crate::ir::pack::bits::{PackBitsError, bits_for, read_varint, write_varint};
use crate::ir::{BlankScope, GlobalDictionary, GlobalTermId, TermRef};

/// Why persisted seal metadata could not be decoded.
#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PartsCodecError {
    /// The bytes ended before the encoding was complete.
    Truncated,
    /// A value is outside its domain or contradicts another value.
    Malformed(&'static str),
    /// Decoding could not allocate the metadata it describes.
    Storage(StorageError),
    /// A dictionary IRI failed lexical recognition.
    Iri(IriError),
}

impl fmt::Display for PartsCodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => f.write_str("persisted page metadata is truncated"),
            Self::Malformed(reason) => write!(f, "persisted page metadata is malformed: {reason}"),
            Self::Storage(error) => {
                write!(f, "persisted page metadata cannot be admitted: {error}")
            }
            Self::Iri(error) => write!(f, "persisted dictionary IRI is invalid: {error}"),
        }
    }
}

impl std::error::Error for PartsCodecError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Storage(error) => Some(error),
            Self::Iri(error) => Some(error),
            Self::Truncated | Self::Malformed(_) => None,
        }
    }
}

impl thin_rust_error::StructuredError for PartsCodecError {
    thin_rust_error::error_visit! {
        Truncated => "paged-parts-truncated" {},
        Malformed(reason) => "paged-parts-malformed" { "reason" => Text(reason) },
        Storage(cause) => "paged-parts-storage" { "cause" => Cause(cause) },
        Iri(cause) => "paged-parts-iri" { "cause" => Cause(cause) },
    }
}

impl From<StorageError> for PartsCodecError {
    /// Wraps a storage refusal as [`Self::Storage`], keeping its typed cause.
    fn from(error: StorageError) -> Self {
        Self::Storage(error)
    }
}

impl From<PackBitsError> for PartsCodecError {
    /// Maps a packed-bit decoding refusal onto the parts codec: a truncated stream
    /// stays [`Self::Truncated`], a malformed one keeps its reason, and a storage
    /// failure keeps its typed cause.
    fn from(error: PackBitsError) -> Self {
        match error {
            PackBitsError::Truncated { .. } => Self::Truncated,
            PackBitsError::Malformed(reason) => Self::Malformed(reason),
            PackBitsError::Storage(error) => Self::Storage(error),
        }
    }
}

/// A bounds-checked cursor over persisted bytes.
pub(crate) struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub(crate) const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    pub(crate) const fn remaining(&self) -> usize {
        self.bytes.len() - self.pos
    }

    pub(crate) fn byte(&mut self) -> Result<u8, PartsCodecError> {
        let byte = *self.bytes.get(self.pos).ok_or(PartsCodecError::Truncated)?;
        self.pos += 1;
        Ok(byte)
    }

    pub(crate) fn varint(&mut self) -> Result<u64, PartsCodecError> {
        Ok(read_varint(self.bytes, &mut self.pos)?)
    }

    pub(crate) fn usize(&mut self) -> Result<usize, PartsCodecError> {
        usize::try_from(self.varint()?)
            .map_err(|_| PartsCodecError::Malformed("a size does not fit this platform"))
    }

    /// An element count, bounded by the remaining bytes because every element
    /// occupies at least one, so a hostile length cannot force a large reservation.
    pub(crate) fn count(&mut self) -> Result<usize, PartsCodecError> {
        let count = self.usize()?;
        if count > self.remaining() {
            return Err(PartsCodecError::Truncated);
        }
        Ok(count)
    }

    pub(crate) fn take(&mut self, len: usize) -> Result<&'a [u8], PartsCodecError> {
        let end = self
            .pos
            .checked_add(len)
            .filter(|&end| end <= self.bytes.len())
            .ok_or(PartsCodecError::Truncated)?;
        let taken = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(taken)
    }

    pub(crate) fn digest(&mut self) -> Result<[u8; 32], PartsCodecError> {
        let mut out = [0_u8; 32];
        out.copy_from_slice(self.take(32)?);
        Ok(out)
    }

    pub(crate) fn u128(&mut self) -> Result<u128, PartsCodecError> {
        let high = u128::from(self.varint()?);
        let low = u128::from(self.varint()?);
        Ok((high << 64) | low)
    }

    pub(crate) fn text(&mut self) -> Result<&'a str, PartsCodecError> {
        let len = self.usize()?;
        std::str::from_utf8(self.take(len)?)
            .map_err(|_| PartsCodecError::Malformed("text is not UTF-8"))
    }
}

pub(crate) fn put_byte(out: &mut Vec<u8>, byte: u8) -> Result<(), PartsCodecError> {
    out.try_reserve(1)
        .map_err(|_| StorageError::AllocationFailed)?;
    out.push(byte);
    Ok(())
}

pub(crate) fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) -> Result<(), PartsCodecError> {
    out.try_reserve(bytes.len())
        .map_err(|_| StorageError::AllocationFailed)?;
    out.extend_from_slice(bytes);
    Ok(())
}

pub(crate) fn put_varint(out: &mut Vec<u8>, value: u64) -> Result<(), PartsCodecError> {
    // Each byte carries seven payload bits, with one byte even for zero.
    out.try_reserve(bits_for(value | 1).div_ceil(7) as usize)
        .map_err(|_| StorageError::AllocationFailed)?;
    write_varint(out, value);
    Ok(())
}

pub(crate) fn put_usize(out: &mut Vec<u8>, value: usize) -> Result<(), PartsCodecError> {
    put_varint(out, value as u64)
}

pub(crate) fn put_u128(out: &mut Vec<u8>, value: u128) -> Result<(), PartsCodecError> {
    put_varint(out, (value >> 64) as u64)?;
    put_varint(out, value as u64)
}

pub(crate) fn put_text(out: &mut Vec<u8>, text: &str) -> Result<(), PartsCodecError> {
    put_usize(out, text.len())?;
    put_bytes(out, text.as_bytes())
}

const TERM_IRI: u8 = 0;
const TERM_BLANK: u8 = 1;
const TERM_LITERAL: u8 = 2;
const TERM_TRIPLE: u8 = 3;

fn put_id(out: &mut Vec<u8>, id: GlobalTermId) -> Result<(), PartsCodecError> {
    put_varint(out, id.index())
}

impl GlobalDictionary {
    /// Append this dictionary's persisted form: every term, in id order, by value.
    ///
    /// A literal's datatype and a triple term's components are written as the
    /// ids of terms that precede them, which holds because interning a term first
    /// interns what it refers to. [`Self::decode`] re-interns in the same order and
    /// therefore reproduces every [`GlobalTermId`] exactly.
    ///
    /// # Errors
    /// Returns a storage or term-address refusal. The destination can retain
    /// a partial dictionary after a refusal.
    pub fn encode(&self, out: &mut Vec<u8>) -> Result<(), PartsCodecError> {
        put_usize(out, self.len())?;
        for index in 0..self.len() {
            let id = GlobalTermId::checked_from_index(index as u64)
                .ok_or(PartsCodecError::Malformed("dictionary id out of range"))?;
            match self.resolve(id) {
                TermRef::Iri(iri) => {
                    put_byte(out, TERM_IRI)?;
                    put_text(out, iri)?;
                }
                TermRef::Blank { label, scope } => {
                    put_byte(out, TERM_BLANK)?;
                    put_text(out, label)?;
                    put_varint(out, u64::from(scope.ordinal()))?;
                }
                TermRef::Literal {
                    lexical,
                    datatype,
                    language,
                    direction,
                } => {
                    put_byte(out, TERM_LITERAL)?;
                    put_text(out, lexical)?;
                    put_id(out, datatype)?;
                    match language {
                        None => put_byte(out, 0)?,
                        Some(tag) => {
                            put_byte(out, 1)?;
                            put_text(out, tag)?;
                        }
                    }
                    put_byte(
                        out,
                        match direction {
                            None => 0,
                            Some(RdfTextDirection::Ltr) => 1,
                            Some(RdfTextDirection::Rtl) => 2,
                        },
                    )?;
                }
                TermRef::Triple { s, p, o } => {
                    put_byte(out, TERM_TRIPLE)?;
                    put_id(out, s)?;
                    put_id(out, p)?;
                    put_id(out, o)?;
                }
            }
        }
        Ok(())
    }

    /// Read a dictionary written by [`Self::encode`].
    ///
    /// # Errors
    /// Returns a typed refusal for a truncated encoding, a reference to a term that
    /// does not precede its user, a repeated term, or an IRI that is not absolute.
    pub fn decode(bytes: &[u8]) -> Result<(Self, usize), PartsCodecError> {
        let mut reader = Reader::new(bytes);
        let dictionary = Self::read(&mut reader)?;
        Ok((dictionary, bytes.len() - reader.remaining()))
    }

    pub(crate) fn read(reader: &mut Reader<'_>) -> Result<Self, PartsCodecError> {
        let count = reader.count()?;
        let mut dictionary = Self::new();
        for index in 0..count {
            let earlier = |reader: &mut Reader<'_>| -> Result<GlobalTermId, PartsCodecError> {
                let referenced = reader.varint()?;
                if referenced >= index as u64 {
                    return Err(PartsCodecError::Malformed(
                        "a dictionary term refers to a later term",
                    ));
                }
                GlobalTermId::checked_from_index(referenced)
                    .ok_or(PartsCodecError::Malformed("dictionary id out of range"))
            };
            let id = match reader.byte()? {
                TERM_IRI => dictionary
                    .intern_iri(reader.text()?)
                    .map_err(|error| match error {
                        IriReadError::Lexical(error) => PartsCodecError::Iri(error),
                        IriReadError::Storage(error) => PartsCodecError::Storage(error),
                    })?,
                TERM_BLANK => {
                    let label = reader.text()?;
                    let ordinal = reader.varint()?;
                    let scope = if ordinal == 0 {
                        BlankScope::DEFAULT
                    } else if ordinal == u64::from(UNBOUND_TRIPLE_BLANK_SCOPE.ordinal()) {
                        UNBOUND_TRIPLE_BLANK_SCOPE
                    } else {
                        allocatable_scope(CapacitySpace::ImportBlankScopes, ordinal)?
                    };
                    dictionary.intern_blank(label, scope)?
                }
                TERM_LITERAL => {
                    let lexical = reader.text()?;
                    let datatype = earlier(reader)?;
                    if !matches!(dictionary.resolve(datatype), TermRef::Iri(_)) {
                        return Err(PartsCodecError::Malformed("literal datatype is not an IRI"));
                    }
                    let language = match reader.byte()? {
                        0 => None,
                        1 => Some(reader.text()?),
                        _ => return Err(PartsCodecError::Malformed("unknown language flag")),
                    };
                    let direction = match reader.byte()? {
                        0 => None,
                        1 => Some(RdfTextDirection::Ltr),
                        2 => Some(RdfTextDirection::Rtl),
                        _ => return Err(PartsCodecError::Malformed("unknown direction")),
                    };
                    dictionary.intern_literal(lexical, datatype, language, direction)?
                }
                TERM_TRIPLE => {
                    let (s, p, o) = (earlier(reader)?, earlier(reader)?, earlier(reader)?);
                    dictionary.intern_triple(s, p, o)?
                }
                _ => return Err(PartsCodecError::Malformed("unknown dictionary term kind")),
            };
            if id.index() != index as u64 {
                return Err(PartsCodecError::Malformed("a dictionary term is repeated"));
            }
        }
        Ok(dictionary)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blank_label::{MAX_ALLOCATED_SCOPE, QUERY_BLANK_SCOPE};

    #[test]
    fn persisted_blank_scopes_preserve_existing_identity_not_query_reservations() {
        for (scope, valid) in [
            (BlankScope(MAX_ALLOCATED_SCOPE), true),
            (UNBOUND_TRIPLE_BLANK_SCOPE, true),
            (QUERY_BLANK_SCOPE, false),
        ] {
            let mut bytes = vec![1, TERM_BLANK];
            put_text(&mut bytes, "b").unwrap();
            put_varint(&mut bytes, u64::from(scope.ordinal())).unwrap();
            if valid {
                let (dictionary, _) = GlobalDictionary::decode(&bytes).unwrap();
                let mut encoded = Vec::new();
                dictionary.encode(&mut encoded).unwrap();
                assert_eq!(encoded, bytes);
            } else {
                assert!(GlobalDictionary::decode(&bytes).is_err());
            }
        }
    }

    #[test]
    fn persisted_literals_require_an_iri_datatype() {
        let mut bytes = vec![3, TERM_BLANK];
        put_text(&mut bytes, "b").unwrap();
        put_varint(&mut bytes, 0).unwrap();
        bytes.push(TERM_IRI);
        put_text(&mut bytes, "https://example.org/datatype").unwrap();
        bytes.push(TERM_LITERAL);
        put_text(&mut bytes, "lexical").unwrap();
        let datatype = bytes.len();
        bytes.extend_from_slice(&[1, 0, 0]);
        assert!(GlobalDictionary::decode(&bytes).is_ok());
        bytes[datatype] = 0;
        assert!(matches!(
            GlobalDictionary::decode(&bytes),
            Err(PartsCodecError::Malformed("literal datatype is not an IRI"))
        ));
    }
}
