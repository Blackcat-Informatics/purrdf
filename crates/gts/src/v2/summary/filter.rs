// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The membership filter of a `summary` and the digest `D` of a term that
//! keys it (P5 §4.5, P5-23b).

use std::io::{self, Write};

use purrdf_hash::sha2::Sha256;
use purrdf_lex::cbor::head;

use super::{BITS, HASHES};
use crate::v2::{MalformedReason, SegmentWriteError, WireError};

/// The form of a literal in a [`TermKey`], by its `literal_form` code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TermKeyForm {
    /// A typed literal; the annotation is its datatype IRI.
    Typed = 1,
    /// A language literal with no base direction; the annotation is its language.
    Language = 2,
    /// A language literal with the base direction `ltr`.
    LanguageLtr = 3,
    /// A language literal with the base direction `rtl`.
    LanguageRtl = 4,
}

/// A term occurrence that a membership filter is keyed by.
///
/// A triple term is keyed by the digests of its three components, which the
/// caller computes once per term definition and reuses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum TermKey<'a> {
    /// An IRI.
    Iri(&'a str),
    /// A literal: its lexical form, its form and its datatype or language
    /// text, exactly as the fold holds them (P3 §6.2a).
    Literal {
        /// The lexical form, generated for a typed value.
        lexical: &'a str,
        /// The form of the literal.
        form: TermKeyForm,
        /// The datatype IRI of a typed literal or the language of a language
        /// literal.
        annotation: &'a str,
    },
    /// A blank node, by its label within the segment.
    Blank(&'a [u8]),
    /// A triple term, by the digests of its subject, predicate and object.
    Triple([[u8; 32]; 3]),
}

/// A sink that absorbs written bytes into a SHA-256 state.
struct Absorb(Sha256);

impl Write for Absorb {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl TermKey<'_> {
    /// The digest `D` of the term: SHA-256 of the deterministic encoding of
    /// its record.
    #[must_use]
    pub fn digest(&self) -> [u8; 32] {
        let mut sink = Absorb(Sha256::new());
        // The sink never fails.
        let _ = self.encode(&mut sink);
        sink.0.finalize()
    }

    fn encode(&self, sink: &mut Absorb) -> io::Result<()> {
        match *self {
            Self::Iri(text) => {
                head::write_head(sink, head::ARRAY, 2)?;
                head::write_head(sink, head::UNSIGNED, 1)?;
                head::write_text(sink, text)
            }
            Self::Literal {
                lexical,
                form,
                annotation,
            } => write_literal(sink, lexical, form, &annotation_digest(annotation)),
            Self::Blank(label) => {
                head::write_head(sink, head::ARRAY, 2)?;
                head::write_head(sink, head::UNSIGNED, 0)?;
                head::write_bytes(sink, label)
            }
            Self::Triple(components) => {
                head::write_head(sink, head::ARRAY, 4)?;
                head::write_head(sink, head::UNSIGNED, 3)?;
                for component in &components {
                    head::write_bytes(sink, component)?;
                }
                Ok(())
            }
        }
    }
}

pub(super) fn annotation_digest(text: &str) -> [u8; 32] {
    let mut sink = Absorb(Sha256::new());
    // The digest sink cannot fail.
    let _ = head::write_text(&mut sink, text);
    sink.0.finalize()
}

pub(super) fn literal_digest(lexical: &str, form: TermKeyForm, annotation: &[u8; 32]) -> [u8; 32] {
    let mut sink = Absorb(Sha256::new());
    // The digest sink cannot fail.
    let _ = write_literal(&mut sink, lexical, form, annotation);
    sink.0.finalize()
}

fn write_literal(
    sink: &mut Absorb,
    lexical: &str,
    form: TermKeyForm,
    annotation: &[u8; 32],
) -> io::Result<()> {
    head::write_head(sink, head::ARRAY, 4)?;
    head::write_head(sink, head::UNSIGNED, 2)?;
    head::write_text(sink, lexical)?;
    head::write_head(sink, head::UNSIGNED, form as u64)?;
    head::write_bytes(sink, annotation)
}

/// The filter of a membership summary: `bits` bits, `hashes` positions per
/// term and an eight-byte seed (P5-23b).
///
/// A filter tests inclusion only. It can report a term that was never
/// inserted and never misses one that was.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MembershipFilter {
    bits: u64,
    hashes: u64,
    seed: [u8; 8],
    bytes: Vec<u8>,
}

impl MembershipFilter {
    /// An empty filter.
    ///
    /// # Errors
    /// Returns [`SegmentWriteError::Summary`] with `out_of_range` unless
    /// `bits` is a multiple of eight from 8 through 524288 and `hashes` is
    /// from 1 through 8, and an I/O error when the filter storage cannot be
    /// reserved.
    pub fn new(bits: u64, hashes: u64, seed: [u8; 8]) -> Result<Self, SegmentWriteError> {
        if !(BITS.0..=BITS.1).contains(&bits) || bits % 8 != 0 {
            return Err(SegmentWriteError::Summary(WireError::new(
                MalformedReason::OutOfRange,
                0,
            )));
        }
        if !(HASHES.0..=HASHES.1).contains(&hashes) {
            return Err(SegmentWriteError::Summary(WireError::new(
                MalformedReason::OutOfRange,
                0,
            )));
        }
        let length = usize::try_from(bits / 8).map_err(io::Error::other)?;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(length).map_err(io::Error::other)?;
        bytes.resize(length, 0);
        Ok(Self {
            bits,
            hashes,
            seed,
            bytes,
        })
    }

    /// The number of bits.
    #[must_use]
    pub const fn bits(&self) -> u64 {
        self.bits
    }

    /// The number of positions one term sets.
    #[must_use]
    pub const fn hashes(&self) -> u64 {
        self.hashes
    }

    /// The seed that every position is derived with.
    #[must_use]
    pub const fn seed(&self) -> &[u8; 8] {
        &self.seed
    }

    /// The filter bytes: bit `j` is mask `2^(j mod 8)` of byte `j / 8`.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Set the positions of the term whose digest `D` is `digest`.
    pub fn insert(&mut self, digest: &[u8; 32]) {
        for index in 0..self.hashes {
            let position = self.position(index, digest);
            self.bytes[(position / 8) as usize] |= 1 << (position % 8);
        }
    }

    /// Whether every position of the term whose digest `D` is `digest` is set.
    #[must_use]
    pub fn contains(&self, digest: &[u8; 32]) -> bool {
        (0..self.hashes).all(|index| {
            let position = self.position(index, digest);
            self.bytes[(position / 8) as usize] & (1 << (position % 8)) != 0
        })
    }

    /// The position `j` of the term whose digest `D` is `digest`.
    fn position(&self, index: u64, digest: &[u8; 32]) -> u64 {
        position_in(self.bits, index, self.seed, digest)
    }
}

/// The position `j` of the `index`-th probe: SHA-256 of the byte `index`, the
/// seed and `digest`, read as a big-endian integer, modulo `bits`.
pub(super) fn position_in(bits: u64, index: u64, seed: [u8; 8], digest: &[u8; 32]) -> u64 {
    let mut hasher = Sha256::new();
    // `index` is below the hash count, which is at most eight.
    hasher.update(&[index as u8]);
    hasher.update(&seed);
    hasher.update(digest);
    let mut remainder = 0_u64;
    for byte in hasher.finalize() {
        // `remainder < bits <= 2^19`, so the product stays far below 2^64.
        remainder = (remainder * 256 + u64::from(byte)) % bits;
    }
    remainder
}
