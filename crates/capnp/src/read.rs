// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::num::NonZeroU32;

use purrdf_events::TextDirection;

use crate::{Dimension, Error, Limits, Position, VERSION, bounded, rdf_capnp, terms_capnp};

/// A one-based reference within a single wire term table.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct WireRef(NonZeroU32);

impl WireRef {
    pub(crate) fn from_count<E>(count: usize) -> Result<Self, Error<E>> {
        u32::try_from(count)
            .ok()
            .and_then(Self::new)
            .ok_or_else(|| Error::overflow("term-reference", count as u128, u128::from(u32::MAX)))
    }

    /// Keep a nonzero wire ordinal. Its table bounds are checked when read.
    #[must_use]
    pub const fn new(value: u32) -> Option<Self> {
        match NonZeroU32::new(value) {
            Some(value) => Some(Self(value)),
            None => None,
        }
    }

    /// The one-based wire ordinal, never a dataset-local term id.
    #[must_use]
    pub const fn ordinal(self) -> u32 {
        self.0.get()
    }

    pub(crate) const fn index(self) -> usize {
        (self.ordinal() - 1) as usize
    }
}

pub(crate) fn reference<E>(
    value: u32,
    maximum: u32,
    position: Position,
) -> Result<WireRef, Error<E>> {
    WireRef::new(value)
        .filter(|_| value <= maximum)
        .ok_or(Error::Reference {
            position,
            reference: value,
            maximum,
        })
}

/// One term's borrowed fields and separately addressable triple children.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Term<'message, Child = WireRef> {
    /// An expanded IRI.
    Iri(&'message str),
    /// A blank node name and its source-local namespace.
    Blank {
        /// Label without the blank-node prefix.
        label: &'message str,
        /// Scope ordinal meaningful only within the particular input.
        scope: u32,
    },
    /// An RDF literal, not a converted primitive value.
    Literal {
        /// Exact lexical form.
        lexical: &'message str,
        /// Expanded datatype IRI.
        datatype: &'message str,
        /// Language tag if present.
        language: Option<&'message str>,
        /// RDF 1.2 base direction if present.
        direction: Option<TextDirection>,
    },
    /// Triple-term children in subject, predicate and object order.
    Triple([Child; 3]),
}

/// One message borrowed from standard unpacked stream framing.
///
/// An aligned buffer is required by the runtime. The message and its borrowed
/// fields cannot outlive the supplied buffer.
pub struct Unpacked<'bytes> {
    message: capnp::message::Reader<capnp::serialize::BufferSegments<&'bytes [u8]>>,
    limits: Limits,
}

impl std::fmt::Debug for Unpacked<'_> {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.debug_struct("Unpacked")
            .field("limits", &self.limits)
            .finish_non_exhaustive()
    }
}

impl<'bytes> Unpacked<'bytes> {
    /// Open exactly one unpacked, aligned framed message without copying it.
    ///
    /// # Errors
    /// Refuses a byte limit violation, invalid framing or a trailing frame.
    /// Reading a segment, including the root, checks eight-byte alignment.
    /// Transport and pointer faults keep their native cause.
    pub fn open(bytes: &'bytes [u8], limits: Limits) -> Result<Self, Error> {
        bounded(Dimension::Bytes, bytes.len(), limits.bytes)?;
        let mut remaining = bytes;
        let message = capnp::serialize::read_message_from_flat_slice(
            &mut remaining,
            limits.reader_options(),
        )?;
        if !remaining.is_empty() {
            return Err(Error::TrailingData);
        }
        Ok(Self { message, limits })
    }

    /// Borrow a caller-defined root under the original traversal and nesting policy.
    ///
    /// # Errors
    /// Returns the original Cap’n Proto pointer or traversal error.
    pub fn root<'a, T: capnp::traits::FromPointerReader<'a>>(&'a self) -> Result<T, Error> {
        self.message.get_root().map_err(Error::from)
    }

    /// Open a borrowed, queryable pack without constructing an owned dataset.
    ///
    /// # Errors
    /// Returns the original envelope, transport or native pack failure.
    pub fn snapshot(
        &self,
        limits: crate::PackLimits,
    ) -> Result<crate::Snapshot<'_>, crate::SnapshotError> {
        crate::Snapshot::from_reader(self.root()?, limits)
    }

    /// Borrow the RDF envelope and check its format and row-count limits.
    ///
    /// # Errors
    /// Refuses an unexpected version, discriminant, pointer or row count.
    pub fn document(&self) -> Result<Document<'_>, Error> {
        Document::from_reader(self.message.get_root()?, self.limits)
    }

    /// Borrow the result-page envelope and validate its structural bounds.
    ///
    /// # Errors
    /// Returns the original transport or result-page refusal.
    pub fn page(&self) -> Result<crate::Page<'_>, Error> {
        crate::Page::from_reader(self.message.get_root()?, self.limits)
    }
}

/// One packed message unpacked into caller-provided aligned workspace.
pub struct Packed<'a> {
    message: capnp::message::Reader<capnp::serialize::NoAllocBufferSegments<&'a [u8]>>,
}
impl std::fmt::Debug for Packed<'_> {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.debug_struct("Packed").finish_non_exhaustive()
    }
}
impl<'bytes> Packed<'bytes> {
    /// Bound the wire bytes and unpack exactly one frame. The expansion stays
    /// within both the supplied workspace and [`Limits::bytes`]. Traversal
    /// is also bounded by the largest addressable slice in words.
    ///
    /// # Errors
    /// Refuses a wire, segment or traversal limit, insufficient scratch,
    /// malformed packed input and trailing bytes.
    pub fn open(
        bytes: &[u8],
        wire_limit: usize,
        scratch: &'bytes mut [capnp::Word],
        limits: Limits,
    ) -> Result<Self, Error> {
        bounded(Dimension::Bytes, bytes.len(), wire_limit)?;
        let mut remaining = bytes;
        let cap = scratch.len().min(limits.bytes / 8);
        let buffer = capnp::Word::words_to_bytes_mut(&mut scratch[..cap]);
        // The packed reader converts the claimed body to bytes and adds the
        // segment table before checking scratch length. Leave the upper half
        // of usize free for the table, including on 32-bit hosts.
        let limits = Limits {
            traversal_words: limits.traversal_words.min(isize::MAX as usize / 8),
            ..limits
        };
        let message = capnp::serialize_packed::read_message_no_alloc(
            &mut remaining,
            buffer,
            limits.reader_options(),
        )?;
        if !remaining.is_empty() {
            return Err(Error::TrailingData);
        }
        Ok(Self { message })
    }

    /// Borrow a caller-defined root under the original traversal and nesting policy.
    ///
    /// # Errors
    /// Returns the original Cap’n Proto pointer or traversal error.
    pub fn root<'a, T: capnp::traits::FromPointerReader<'a>>(&'a self) -> Result<T, Error> {
        self.message.get_root().map_err(Error::from)
    }

    /// Open a borrowed, queryable pack without constructing an owned dataset.
    ///
    /// # Errors
    /// Returns the original envelope, transport or native pack failure.
    pub fn snapshot(
        &self,
        limits: crate::PackLimits,
    ) -> Result<crate::Snapshot<'_>, crate::SnapshotError> {
        crate::Snapshot::from_reader(self.root()?, limits)
    }
}

/// The semantic payload selected by a versioned envelope.
#[derive(Clone, Copy, Debug)]
pub enum Payload {
    /// One standalone term and its dependency table.
    Term(WireRef),
    /// A dataset with separate statement and named-graph streams.
    Dataset,
}

/// A borrowed envelope. Structural and RDF validation continue as data is read.
#[derive(Clone, Copy, Debug)]
pub struct Document<'message> {
    flat: Flat<'message>,
    content: Content<'message>,
    pub(crate) rows: usize,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Content<'message> {
    Term(WireRef),
    Dataset(rdf_capnp::dataset::Reader<'message>),
}

impl<'message> Document<'message> {
    /// Attach to a generated reader from a caller-owned message.
    ///
    /// Set the reader's traversal and nesting via [`Limits::reader_options`]
    /// before obtaining this root, and admit the underlying framed bytes.
    /// Logical row and text limits remain independent of transport limits.
    ///
    /// # Errors
    /// Refuses an unknown version or discriminant, a reserved or missing arm,
    /// invalid list pointers, a root outside the term table, or an excess
    /// row count. Individual term fields are checked when accessed.
    pub fn from_reader(
        reader: rdf_capnp::message::Reader<'message>,
        limits: Limits,
    ) -> Result<Self, Error> {
        use rdf_capnp::message::Which;
        let version = reader.get_version();
        if version != VERSION {
            return Err(Error::Version(version));
        }
        match reader.which()? {
            Which::Unset(()) => Err(Error::Missing("message payload")),
            Which::Term(term) => {
                let term = term?;
                let flat = Flat {
                    terms: term.get_terms()?,
                    limits,
                };
                bounded(Dimension::Nodes, flat.len() as usize, limits.nodes)?;
                let root = reference(term.get_root(), flat.len(), Position::Root)?;
                Ok(Self {
                    flat,
                    content: Content::Term(root),
                    rows: flat.len() as usize,
                })
            }
            Which::Dataset(dataset) => {
                let dataset = dataset?;
                let flat = Flat {
                    terms: dataset.get_terms()?,
                    limits,
                };
                let count = [
                    flat.len(),
                    dataset.get_asserted()?.len(),
                    dataset.get_reifiers()?.len(),
                    dataset.get_annotations()?.len(),
                    dataset.get_named_graphs()?.len(),
                ]
                .into_iter()
                .try_fold(0_usize, |total, rows| {
                    crate::import::add(total, rows as usize)
                })?;
                bounded(Dimension::Nodes, count, limits.nodes)?;
                Ok(Self {
                    flat,
                    content: Content::Dataset(dataset),
                    rows: count,
                })
            }
        }
    }

    /// Which document the envelope holds.
    #[must_use]
    pub const fn payload(&self) -> Payload {
        match self.content {
            Content::Term(root) => Payload::Term(root),
            Content::Dataset(_) => Payload::Dataset,
        }
    }

    /// Borrow the message's term table, without building a dataset.
    #[must_use]
    pub const fn terms(&self) -> Flat<'message> {
        self.flat
    }

    pub(crate) const fn content(&self) -> Content<'message> {
        self.content
    }
}

/// A borrowed RDF term table. A shallow term read does not allocate or follow
/// triple children, and text points into the message.
#[derive(Clone, Copy, Debug)]
pub struct Flat<'message> {
    pub(crate) terms: capnp::struct_list::Reader<'message, terms_capnp::term::Owned>,
    pub(crate) limits: Limits,
}

impl<'message> Flat<'message> {
    /// Number of wire term rows.
    #[must_use]
    pub fn len(self) -> u32 {
        self.terms.len()
    }

    /// Whether this term table contains no rows.
    #[must_use]
    pub fn is_empty(self) -> bool {
        self.terms.is_empty()
    }

    /// Borrow one term by its wire reference.
    ///
    /// # Errors
    /// Checks the selected arm, UTF-8, configured lexical byte ceiling,
    /// child-before-parent references and the literal datatype's IRI kind.
    /// A full import additionally invokes native RDF validation.
    pub fn term(self, id: WireRef) -> Result<Term<'message>, Error> {
        use terms_capnp::term::Which;
        let maximum = reference(id.ordinal(), self.len(), Position::Root)?.ordinal() - 1;
        let row = self.terms.get(maximum);
        match row.which()? {
            Which::Unset(()) => Err(Error::Missing("term value")),
            Which::Iri(iri) => Ok(Term::Iri(text(iri?, self.limits)?)),
            Which::Blank(blank) => {
                let blank = blank?;
                Ok(Term::Blank {
                    label: text(blank.get_label()?, self.limits)?,
                    scope: blank.get_scope(),
                })
            }
            Which::Literal(value) => {
                let value = value?;
                let datatype = reference(value.get_datatype(), maximum, Position::Datatype)?;
                let Which::Iri(iri) = self.terms.get(datatype.ordinal() - 1).which()? else {
                    return Err(Error::Kind(Position::Datatype));
                };
                let language = text(value.get_language()?, self.limits)?;
                Ok(Term::Literal {
                    lexical: text(value.get_lexical()?, self.limits)?,
                    datatype: text(iri?, self.limits)?,
                    language: (!language.is_empty()).then_some(language),
                    direction: match value.get_direction()? {
                        terms_capnp::Direction::None => None,
                        terms_capnp::Direction::Ltr => Some(TextDirection::Ltr),
                        terms_capnp::Direction::Rtl => Some(TextDirection::Rtl),
                    },
                })
            }
            Which::Triple(triple) => {
                let triple = triple?;
                Ok(Term::Triple([
                    reference(triple.get_subject(), maximum, Position::Subject)?,
                    reference(triple.get_predicate(), maximum, Position::Predicate)?,
                    reference(triple.get_object(), maximum, Position::Object)?,
                ]))
            }
        }
    }
}

pub(crate) fn text(value: capnp::text::Reader<'_>, limits: Limits) -> Result<&str, Error> {
    bounded(Dimension::Bytes, value.len(), limits.bytes)?;
    Ok(value.to_str()?)
}
