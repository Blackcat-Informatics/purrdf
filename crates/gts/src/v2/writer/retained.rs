// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The fold an incrementally written segment keeps so that it can label
//! itself when it is closed.
//!
//! The closing index states the statistics and the content digest of the
//! segment's own fold. A writer that streams frames to its sink cannot read
//! them back, so a closable writer mirrors what it writes: each term definition
//! becomes a term of an [`RdfFold`], each row a line, and each blob declaration
//! an entry of the blob set. The mirror is keyed by the segment's dictionary
//! identifiers, so a term that a bounded term table defines again, under a new
//! identifier, folds to the one term the reader folds it to.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::io;

use crate::v2::{
    BlobEntry, FrameType, Line, LiteralDirection, LiteralValue, RdfFold, Row, Term, TermId,
    TypedValue, ValueName,
};

use super::SegmentWriteError;
use super::rdf::{Definition, Form};

type Digest = [u8; crate::v2::DIGEST_LENGTH];

/// The declarations of one blob, as the reader unions them.
#[derive(Debug)]
struct Declared {
    length: u64,
    present: bool,
    media_types: Vec<String>,
}

/// The mirror of a closable segment, and whether the segment has been closed.
#[derive(Debug, Default)]
pub(super) struct Retained {
    fold: RdfFold,
    /// The fold term of each dictionary identifier, in identifier order.
    ids: Vec<TermId>,
    blobs: BTreeMap<Digest, Declared>,
    closed: bool,
}

impl Retained {
    /// Refuse a frame that the closed segment can no longer take, or whose
    /// content the closing index cannot cover.
    pub(super) fn admit(&self, frame_type: FrameType) -> Result<(), SegmentWriteError> {
        if self.closed {
            return Err(SegmentWriteError::Closed);
        }
        match frame_type {
            FrameType::Terms
            | FrameType::Quads
            | FrameType::ReifierBindings
            | FrameType::Annotations
            | FrameType::EmptyGraphs
            | FrameType::Blob
            | FrameType::External
            | FrameType::Commit
            | FrameType::Index
            | FrameType::StructuralIndex
            | FrameType::Summary
            | FrameType::StringIndex
            | FrameType::SourceIndex
            | FrameType::Parity => Ok(()),
            _ => Err(SegmentWriteError::UncoveredContent { frame_type }),
        }
    }

    pub(super) fn ensure_open(&self) -> Result<(), SegmentWriteError> {
        if self.closed {
            Err(SegmentWriteError::Closed)
        } else {
            Ok(())
        }
    }

    pub(super) const fn close(&mut self) {
        self.closed = true;
    }

    pub(super) const fn is_closed(&self) -> bool {
        self.closed
    }

    pub(super) const fn fold(&self) -> &RdfFold {
        &self.fold
    }

    /// Refuse term definitions that name content outside the segment.
    pub(super) fn check_definitions(terms: &[Definition<'_>]) -> Result<(), SegmentWriteError> {
        if terms
            .iter()
            .any(|term| matches!(term, Definition::LiteralRef(..) | Definition::ValueRef(_)))
        {
            return Err(SegmentWriteError::UncoveredContent {
                frame_type: FrameType::Terms,
            });
        }
        Ok(())
    }

    fn fold_id(&self, wire: u64) -> io::Result<TermId> {
        usize::try_from(wire)
            .ok()
            .and_then(|index| self.ids.get(index))
            .copied()
            .ok_or_else(|| io::Error::other("a GTS row or term names an undefined term"))
    }

    fn optional(&self, wire: Option<u64>) -> io::Result<Option<TermId>> {
        wire.map(|wire| self.fold_id(wire)).transpose()
    }

    /// Mirror one written terms frame whose first definition has dictionary
    /// identifier `first`.
    pub(super) fn define(&mut self, terms: &[Definition<'_>], first: u64) -> io::Result<()> {
        if first != self.ids.len() as u64 {
            return Err(io::Error::other(
                "a GTS terms frame does not continue the dictionary",
            ));
        }
        self.ids
            .try_reserve(terms.len())
            .map_err(io::Error::other)?;
        for &definition in terms {
            let id = match definition {
                Definition::Iri(text) => self.fold.intern_term(Term::Iri(Cow::Borrowed(text))),
                Definition::Literal(lexical, form) => {
                    let lexical = Cow::Borrowed(lexical);
                    let term = match form {
                        Form::Typed(datatype) => Term::Typed {
                            lexical,
                            datatype: self.fold_id(datatype)?,
                        },
                        Form::Language(language) => language_term(lexical, language, None),
                        Form::LeftToRight(language) => {
                            language_term(lexical, language, Some(LiteralDirection::LeftToRight))
                        }
                        Form::RightToLeft(language) => {
                            language_term(lexical, language, Some(LiteralDirection::RightToLeft))
                        }
                    };
                    self.fold.intern_term(term)
                }
                Definition::Blank(label) => self.fold.intern_term(Term::Blank {
                    segment: 0,
                    label: Cow::Borrowed(label.bytes()),
                }),
                Definition::Triple(terms) => {
                    let [subject, predicate, object] = terms;
                    let triple = [
                        self.fold_id(subject)?,
                        self.fold_id(predicate)?,
                        self.fold_id(object)?,
                    ];
                    self.fold.intern_term(Term::Triple(triple))
                }
                Definition::Value(value) => self.fold.intern_literal_value(typed(value)),
                Definition::LiteralRef(..) | Definition::ValueRef(_) => {
                    return Err(io::Error::other(
                        "a GTS value reference lies outside the closing index",
                    ));
                }
            }
            .map_err(io::Error::other)?;
            // Capacity for every definition was reserved above.
            self.ids.push(id);
        }
        Ok(())
    }

    /// Mirror one written row frame.
    pub(super) fn rows(&mut self, rows: &[Row]) -> io::Result<()> {
        for &row in rows {
            let line = match row {
                Row::Quad([s, p, o], graph) => Line::Quad(
                    [self.fold_id(s)?, self.fold_id(p)?, self.fold_id(o)?],
                    self.optional(graph)?,
                ),
                Row::ReifierBinding([reifier, triple], graph) => Line::ReifierBinding(
                    [self.fold_id(reifier)?, self.fold_id(triple)?],
                    self.optional(graph)?,
                ),
                Row::Annotation([r, p, o], count, graph) => Line::Annotation(
                    [self.fold_id(r)?, self.fold_id(p)?, self.fold_id(o)?],
                    count,
                    self.optional(graph)?,
                ),
                Row::EmptyGraph(graph) => Line::EmptyGraph(self.fold_id(graph)?),
            };
            self.fold.add_line(line).map_err(io::Error::other)?;
        }
        Ok(())
    }

    /// Mirror one written blob declaration. `present` states that the frame
    /// carries the blob's bytes.
    pub(super) fn blob(
        &mut self,
        name: ValueName,
        present: bool,
        media_type: Option<&str>,
    ) -> io::Result<()> {
        let declared = self.blobs.entry(name.digest).or_insert_with(|| Declared {
            length: name.length,
            present: false,
            media_types: Vec::new(),
        });
        declared.present |= present;
        if let Some(media_type) = media_type {
            // Canonical CBOR text headers compare by byte length before text.
            if let Err(at) = declared.media_types.binary_search_by(|have| {
                (have.len(), have.as_str()).cmp(&(media_type.len(), media_type))
            }) {
                let mut owned = String::new();
                owned
                    .try_reserve_exact(media_type.len())
                    .map_err(io::Error::other)?;
                owned.push_str(media_type);
                declared
                    .media_types
                    .try_reserve(1)
                    .map_err(io::Error::other)?;
                declared.media_types.insert(at, owned);
            }
        }
        Ok(())
    }

    /// The blob set in qualified-name order.
    pub(super) fn blob_entries(&self) -> io::Result<Vec<BlobEntry<'_>>> {
        let mut entries = Vec::new();
        entries
            .try_reserve_exact(self.blobs.len())
            .map_err(io::Error::other)?;
        entries.extend(self.blobs.iter().map(|(digest, declared)| {
            BlobEntry {
                name: ValueName {
                    digest: *digest,
                    length: declared.length,
                },
                present: declared.present,
                media_types: declared
                    .media_types
                    .iter()
                    .map(|media| Cow::Borrowed(media.as_str()))
                    .collect(),
            }
        }));
        Ok(entries)
    }
}

fn language_term<'a>(
    lexical: Cow<'a, str>,
    language: &'a str,
    direction: Option<LiteralDirection>,
) -> Term<'a> {
    Term::Language {
        lexical,
        language: Cow::Borrowed(language),
        direction,
    }
}

fn typed(value: &LiteralValue) -> TypedValue<'_> {
    match value {
        LiteralValue::Boolean(value) => TypedValue::Boolean(*value),
        LiteralValue::Unsigned(value) => TypedValue::Unsigned(*value),
        LiteralValue::Integer(value) => TypedValue::Integer(*value),
        LiteralValue::Time(seconds, nanoseconds) => TypedValue::Time {
            seconds: *seconds,
            nanoseconds: *nanoseconds,
        },
        LiteralValue::Octets(bytes) => TypedValue::Octets(bytes),
    }
}
