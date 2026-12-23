// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use core::num::NonZeroU64;
use std::io::{self, Write};

use purrdf_lex::cbor::head;

use crate::v2::fields::Fields;

use super::SnapshotError;

/// Ordered access paths over the same global quad set in a native layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum QuadOrder {
    /// Subject, predicate, object, graph.
    Spog = 1,
    /// Predicate, object, subject, graph.
    Posg = 2,
    /// Object, subject, predicate, graph.
    Ospg = 3,
    /// Graph, subject, predicate, object.
    Gspo = 4,
    /// Subject, object, predicate, graph.
    Sopg = 5,
    /// Predicate, subject, object, graph.
    Psog = 6,
    /// Object, predicate, subject, graph.
    Opsg = 7,
    /// Graph, predicate, object, subject.
    Gpos = 8,
    /// Graph, object, subject, predicate.
    Gosp = 9,
}

impl QuadOrder {
    /// Every assigned order in wire-code order.
    pub const ALL: [Self; 9] = [
        Self::Spog,
        Self::Posg,
        Self::Ospg,
        Self::Gspo,
        Self::Sopg,
        Self::Psog,
        Self::Opsg,
        Self::Gpos,
        Self::Gosp,
    ];

    pub(super) fn from_code(code: u64) -> Result<Self, SnapshotError> {
        let index = code.checked_sub(1).and_then(|v| usize::try_from(v).ok());
        index
            .and_then(|i| Self::ALL.get(i).copied())
            .ok_or(SnapshotError::Structure)
    }

    pub(super) const fn family(self) -> usize {
        self as usize + 1
    }

    pub(super) const fn permutation(self) -> [usize; 4] {
        match self {
            Self::Spog => [0, 1, 2, 3],
            Self::Posg => [1, 2, 0, 3],
            Self::Ospg => [2, 0, 1, 3],
            Self::Gspo => [3, 0, 1, 2],
            Self::Sopg => [0, 2, 1, 3],
            Self::Psog => [1, 0, 2, 3],
            Self::Opsg => [2, 1, 0, 3],
            Self::Gpos => [3, 1, 2, 0],
            Self::Gosp => [3, 2, 0, 1],
        }
    }

    pub(super) fn key(self, spog: [u64; 4]) -> [u64; 4] {
        self.permutation().map(|i| spog[i])
    }

    pub(super) fn spog(self, key: [u64; 4]) -> [u64; 4] {
        let mut row = [0; 4];
        for (i, value) in self.permutation().into_iter().zip(key) {
            row[i] = value;
        }
        row
    }
}

/// The literal forms in snapshot term order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum NativeLiteralForm {
    /// The qualifier is a datatype IRI.
    Typed = 1,
    /// Language tag without direction.
    Language = 2,
    /// Left-to-right language literal.
    LeftToRight = 3,
    /// Right-to-left language literal.
    RightToLeft = 4,
}

/// A nonrecursive dictionary key. Triple component ranks belong to this manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum NativeTermKey<'a> {
    /// Bytewise IRI text.
    Iri(&'a str),
    /// Lexical form, form code and datatype IRI or language text.
    Literal(&'a str, NativeLiteralForm, &'a str),
    /// Canonical blank position in the selected projection.
    Blank(u64),
    /// Depth followed by three component ranks, in subject/predicate/object order.
    Triple(NonZeroU64, [NonZeroU64; 3]),
}

impl<'a> NativeTermKey<'a> {
    pub(super) fn read(f: &mut Fields<'a>) -> Result<Self, SnapshotError> {
        let width = f.array()?;
        let tag = f.uint()?;
        let key = match (tag, width) {
            (1, 2) => Self::Iri(f.text()?),
            (2, 4) => {
                let lexical = f.text()?;
                let form = match f.uint()? {
                    1 => NativeLiteralForm::Typed,
                    2 => NativeLiteralForm::Language,
                    3 => NativeLiteralForm::LeftToRight,
                    4 => NativeLiteralForm::RightToLeft,
                    _ => return Err(SnapshotError::Structure),
                };
                Self::Literal(lexical, form, f.text()?)
            }
            (3, 2) => {
                let mut label = Fields::new(f.bytes()?);
                let position = label.uint()?;
                label.finish()?;
                Self::Blank(position)
            }
            (4, 5) => {
                let mut next = || NonZeroU64::new(f.uint()?).ok_or(SnapshotError::Structure);
                Self::Triple(next()?, [next()?, next()?, next()?])
            }
            _ => return Err(SnapshotError::Structure),
        };
        Ok(key)
    }

    pub(super) fn write(self, out: &mut impl Write) -> io::Result<()> {
        match self {
            Self::Iri(s) => {
                out.write_all(&[0x82, 1])?;
                head::write_text(out, s)
            }
            Self::Literal(lex, form, qualifier) => {
                out.write_all(&[0x84, 2])?;
                head::write_text(out, lex)?;
                out.write_all(&[form as u8])?;
                head::write_text(out, qualifier)
            }
            Self::Blank(n) => {
                out.write_all(&[0x82, 3])?;
                head::with_encoded_head(head::UNSIGNED, n, |bytes| head::write_bytes(out, bytes))
            }
            Self::Triple(depth, ids) => {
                out.write_all(&[0x85, 4])?;
                for value in std::iter::once(depth).chain(ids) {
                    head::write_head(out, head::UNSIGNED, value.get())?;
                }
                Ok(())
            }
        }
    }
}
