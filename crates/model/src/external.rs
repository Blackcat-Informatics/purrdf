// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The external enum representation for self-describing codecs.
//!
//! A unit variant is its name as text. Every other variant is a map with one
//! text key, the variant name, whose value is the payload: the value itself
//! for a newtype variant, a tuple for a tuple variant and a record for a
//! record variant. A codec that carries text, text-keyed maps, tuples and
//! records gets derived enums by wrapping its reader and writer in
//! [`ExternalEnumReader`] and [`ExternalEnumWriter`]. Other wire tag choices
//! (internal, adjacent and untagged) are refused at the variant.
//!
//! The adapters keep one frame for each open compound. That storage is
//! admitted through the wrapped codec's own document account, given by
//! [`DocumentStorage`], so a configured allocation ceiling bounds the codec
//! and the adapter together. The frame buffer is released when the root value
//! completes.

use std::borrow::Cow;

use purrdf_lex::allocation::{Admission, Memory};

use crate::{
    Compound, EnumTag, Event, ModelError, ModelPath, ReadHint, Scalar, Shape, ValueReader,
    ValueWriter, VariantAlias, VariantDescription, VariantPayload, VariantShape,
};

/// The allocation account that bounds one document of a reader or writer.
///
/// [`ExternalEnumReader`] and [`ExternalEnumWriter`] admit their frame stacks
/// through this account, so the wrapped codec's ceiling covers them too. A
/// codec that keeps its own account in a [`DocumentAccount`] lends it here.
pub trait DocumentStorage {
    /// The admission policy of the document's account.
    type Admission: Admission + ?Sized;

    /// Run `body` with the document's account resumed at its live total, and
    /// keep the total `body` leaves admitted, whether it succeeds or fails.
    ///
    /// # Errors
    /// Returns the failure of `body`, including the account's admission refusal.
    fn document_memory<T, E>(
        &mut self,
        body: impl FnOnce(&mut Memory<'_, Self::Admission>) -> Result<T, E>,
    ) -> Result<T, E>;
}

/// An admission policy with the live byte total it has granted to one
/// document.
///
/// The account lives and dies with the reader or writer of its document.
/// Dropping it refunds nothing and checks nothing, so a codec can drop a
/// refused document's storage in any order; storage that outlives a document
/// is released through [`DocumentStorage::document_memory`] by its owner.
#[derive(Debug, Default)]
pub struct DocumentAccount<A> {
    admission: A,
    live: usize,
}

impl<A> DocumentAccount<A> {
    /// An account with nothing admitted under `admission`.
    #[must_use]
    pub const fn new(admission: A) -> Self {
        Self { admission, live: 0 }
    }

    /// The bytes this account has admitted and not released.
    #[must_use]
    pub const fn live(&self) -> usize {
        self.live
    }
}

impl<A: Admission> DocumentStorage for DocumentAccount<A> {
    type Admission = A;

    fn document_memory<T, E>(
        &mut self,
        body: impl FnOnce(&mut Memory<'_, A>) -> Result<T, E>,
    ) -> Result<T, E> {
        let mut memory = Memory::resume(&mut self.admission, self.live);
        let result = body(&mut memory);
        self.live = memory.admitted_bytes();
        result
    }
}

fn push_frame<F>(
    path: &ModelPath<'_>,
    account: &mut impl DocumentStorage,
    frames: &mut Vec<F>,
    frame: F,
) -> Result<(), ModelError> {
    account
        .document_memory(|memory| memory.push(frames, frame))
        .map_err(|cause| ModelError::storage(path, cause))
}

/// Return an empty frame buffer's capacity to the document account once the
/// root value has completed.
fn release_frames<F>(
    path: &ModelPath<'_>,
    account: &mut impl DocumentStorage,
    frames: &mut Vec<F>,
) -> Result<(), ModelError> {
    if !frames.is_empty() || frames.capacity() == 0 {
        return Ok(());
    }
    let frames = std::mem::take(frames);
    account
        .document_memory(|memory| memory.release_vec(frames))
        .map_err(|cause| ModelError::storage(path, cause))
}

#[derive(Clone, Copy, Debug)]
enum WriteFrame {
    /// A compound the inner writer opened and closes itself.
    Plain,
    /// A unit variant already written as its name.
    Unit,
    /// A variant map, with a payload tuple or record when `container` is set.
    Variant { container: bool },
}

/// Write [`Compound::Variant`] events in the external enum representation.
///
/// All other events pass to the inner writer unchanged. After a refused event
/// from the adapter or the inner writer, the writer refuses more events and
/// cannot report complete output.
#[derive(Debug)]
pub struct ExternalEnumWriter<W> {
    inner: W,
    frames: Vec<WriteFrame>,
    failed: bool,
}

impl<W> ExternalEnumWriter<W> {
    /// Wrap a writer that carries text, text-keyed maps, tuples and records.
    #[must_use]
    pub const fn new(inner: W) -> Self {
        Self {
            inner,
            frames: Vec::new(),
            failed: false,
        }
    }

    /// The wrapped writer.
    #[must_use]
    pub const fn get_ref(&self) -> &W {
        &self.inner
    }

    /// Unwrap the inner writer.
    #[must_use]
    pub fn into_inner(self) -> W {
        self.inner
    }
}

fn external_tag(path: &ModelPath<'_>, tag: EnumTag) -> Result<(), ModelError> {
    if tag == EnumTag::External {
        Ok(())
    } else {
        Err(ModelError::mismatch(path, "external enum representation"))
    }
}

impl<W: ValueWriter + DocumentStorage> ExternalEnumWriter<W> {
    fn variant(
        &mut self,
        path: &ModelPath<'_>,
        name: &str,
        shape: VariantShape,
        members: Option<usize>,
    ) -> Result<(), ModelError> {
        let frame = if shape == VariantShape::Unit {
            if members.is_some_and(|count| count != 0) {
                return Err(ModelError::mismatch(path, "unit variant without members"));
            }
            self.inner
                .write(path, Event::Scalar(Scalar::Text(Cow::Borrowed(name))))?;
            WriteFrame::Unit
        } else {
            self.inner.write(
                path,
                Event::Begin {
                    kind: Compound::Map,
                    members: Some(1),
                },
            )?;
            self.inner
                .write(path, Event::Scalar(Scalar::Text(Cow::Borrowed(name))))?;
            let container = match shape {
                VariantShape::Tuple => Some(Compound::Tuple),
                VariantShape::Record => Some(Compound::Record),
                VariantShape::Unit | VariantShape::Newtype => None,
            };
            let has_container = container.is_some();
            if let Some(kind) = container {
                self.inner.write(path, Event::Begin { kind, members })?;
            }
            WriteFrame::Variant {
                container: has_container,
            }
        };
        push_frame(path, &mut self.inner, &mut self.frames, frame)
    }

    fn event(&mut self, path: &ModelPath<'_>, event: Event<'_>) -> Result<(), ModelError> {
        if matches!(self.frames.last(), Some(WriteFrame::Unit)) && event != Event::End {
            return Err(ModelError::mismatch(path, "end of unit variant"));
        }
        match event {
            Event::Begin {
                kind: Compound::Variant { name, shape, .. },
                members,
            } => self.variant(path, &name, shape, members),
            Event::Begin {
                kind:
                    Compound::TaggedVariant {
                        name, shape, tag, ..
                    },
                members,
            } => {
                external_tag(path, tag)?;
                self.variant(path, &name, shape, members)
            }
            Event::Begin { kind, members } => {
                push_frame(path, &mut self.inner, &mut self.frames, WriteFrame::Plain)?;
                self.inner.write(path, Event::Begin { kind, members })
            }
            Event::End => {
                match self.frames.pop() {
                    Some(WriteFrame::Unit) => {}
                    Some(WriteFrame::Variant { container: true }) => {
                        self.inner.write(path, Event::End)?;
                        self.inner.write(path, Event::End)?;
                    }
                    Some(WriteFrame::Plain | WriteFrame::Variant { container: false }) | None => {
                        self.inner.write(path, Event::End)?;
                    }
                }
                release_frames(path, &mut self.inner, &mut self.frames)
            }
            event => self.inner.write(path, event),
        }
    }
}

impl<W: ValueWriter + DocumentStorage> ValueWriter for ExternalEnumWriter<W> {
    fn write(&mut self, path: &ModelPath<'_>, event: Event<'_>) -> Result<(), ModelError> {
        if self.failed {
            return Err(ModelError::mismatch(path, "writer without a failed event"));
        }
        let result = self.event(path, event);
        self.failed = result.is_err();
        result
    }

    fn finish(&mut self, path: &ModelPath<'_>) -> Result<(), ModelError> {
        if self.failed {
            return Err(ModelError::mismatch(path, "writer without a failed event"));
        }
        // A unit variant's begin reaches the inner writer as a complete
        // scalar, so only this stack shows that its end is missing.
        let result = if self.frames.is_empty() {
            self.inner.finish(path)
        } else {
            Err(ModelError::mismatch(path, "complete external enum value"))
        };
        self.failed = result.is_err();
        result
    }
}

#[derive(Clone, Copy, Debug)]
enum ReadFrame {
    /// A compound the inner reader opened and closes itself.
    Plain,
    /// A unit variant read from its name; its end is not on the wire.
    Unit,
    /// A variant map, with a payload tuple or record when `container` is set.
    Variant { container: bool },
}

/// Read the external enum representation as [`Compound::Variant`] events.
///
/// The reader selects the variant from the name on the wire, including a read
/// alias, and reports the payload shape the enum description gives it. An
/// unknown name, a unit variant written as a map, a payload variant written
/// as text and a map with more than one member are refused with the model
/// path of the variant. All other events pass from the inner reader unchanged.
#[derive(Debug)]
pub struct ExternalEnumReader<R> {
    inner: R,
    frames: Vec<ReadFrame>,
}

impl<R> ExternalEnumReader<R> {
    /// Wrap a reader that supplies text, text-keyed maps, tuples and records.
    #[must_use]
    pub const fn new(inner: R) -> Self {
        Self {
            inner,
            frames: Vec::new(),
        }
    }

    /// The wrapped reader.
    #[must_use]
    pub const fn get_ref(&self) -> &R {
        &self.inner
    }

    /// The wrapped reader, for adapter-specific state.
    pub const fn get_mut(&mut self) -> &mut R {
        &mut self.inner
    }

    /// Unwrap the inner reader.
    #[must_use]
    pub fn into_inner(self) -> R {
        self.inner
    }
}

fn external_variants(
    shape: Shape,
) -> Option<(&'static [VariantDescription], &'static [VariantAlias])> {
    match shape {
        Shape::Enum(variants) => Some((variants, &[])),
        Shape::TaggedEnum {
            variants,
            aliases,
            tag: EnumTag::External,
        } => Some((variants, aliases)),
        _ => None,
    }
}

fn find_variant(
    name: &str,
    variants: &'static [VariantDescription],
    aliases: &'static [VariantAlias],
) -> Option<VariantPayload> {
    variants
        .iter()
        .find(|variant| variant.name == name)
        .or_else(|| {
            let alias = aliases.iter().find(|alias| alias.name == name)?;
            variants.get(usize::try_from(alias.ordinal).ok()?)
        })
        .map(|variant| variant.payload)
}

/// The variant shape and, for a tuple or record payload, its container hint.
const fn payload_shape(payload: VariantPayload) -> (VariantShape, Option<Shape>) {
    match payload {
        VariantPayload::Unit => (VariantShape::Unit, None),
        VariantPayload::Newtype(_) | VariantPayload::MappedNewtype(_) => {
            (VariantShape::Newtype, None)
        }
        VariantPayload::Tuple(members) => (VariantShape::Tuple, Some(Shape::Tuple(members))),
        VariantPayload::MappedTuple(members) => {
            (VariantShape::Tuple, Some(Shape::MappedTuple(members)))
        }
        VariantPayload::Record(fields) => (VariantShape::Record, Some(Shape::Record(fields))),
        VariantPayload::MappedRecord(members) => {
            (VariantShape::Record, Some(Shape::MappedRecord(members)))
        }
    }
}

impl<'de, R: ValueReader<'de> + DocumentStorage> ExternalEnumReader<R> {
    fn variant(
        &mut self,
        path: &ModelPath<'_>,
        event: Event<'de>,
        variants: &'static [VariantDescription],
        aliases: &'static [VariantAlias],
    ) -> Result<Event<'de>, ModelError> {
        let (name, written_as_map) = match event {
            Event::Scalar(Scalar::Text(name)) => (name, false),
            Event::Begin {
                kind: kind @ (Compound::Map | Compound::Record),
                members,
            } => {
                if members.is_some_and(|count| count != 1) {
                    return Err(ModelError::mismatch(path, "one-member variant map"));
                }
                let key = if kind == Compound::Record {
                    self.inner.read(path, ReadHint::Field)?
                } else {
                    self.inner.read(path, ReadHint::Value(Shape::Text))?
                };
                match key {
                    Some(Event::Field(name) | Event::Scalar(Scalar::Text(name))) => (name, true),
                    _ => return Err(ModelError::mismatch(path, "variant name")),
                }
            }
            _ => {
                return Err(ModelError::mismatch(
                    path,
                    "variant name or one-member variant map",
                ));
            }
        };
        let at = path.key(&name);
        let payload = find_variant(&name, variants, aliases)
            .ok_or_else(|| ModelError::mismatch(&at, "known enum variant"))?;
        let (shape, container) = payload_shape(payload);
        if (shape == VariantShape::Unit) == written_as_map {
            return Err(ModelError::mismatch(
                &at,
                if written_as_map {
                    "unit variant written as its name"
                } else {
                    "payload variant written as a one-member map"
                },
            ));
        }
        let (frame, members) = match container {
            None if shape == VariantShape::Unit => (ReadFrame::Unit, Some(0)),
            None => (ReadFrame::Variant { container: false }, Some(1)),
            Some(hint) => {
                let expected = if shape == VariantShape::Tuple {
                    Compound::Tuple
                } else {
                    Compound::Record
                };
                match self.inner.read(&at, ReadHint::Value(hint))? {
                    Some(Event::Begin { kind, members }) if kind == expected => {
                        (ReadFrame::Variant { container: true }, members)
                    }
                    _ => {
                        return Err(ModelError::mismatch(
                            &at,
                            if shape == VariantShape::Tuple {
                                "tuple variant payload"
                            } else {
                                "record variant payload"
                            },
                        ));
                    }
                }
            }
        };
        push_frame(path, &mut self.inner, &mut self.frames, frame)?;
        Ok(Event::Begin {
            kind: Compound::Variant {
                name,
                ordinal: None,
                shape,
            },
            members,
        })
    }

    fn end(&mut self, path: &ModelPath<'_>) -> Result<Event<'de>, ModelError> {
        if matches!(
            self.frames.pop(),
            Some(ReadFrame::Variant { container: true })
        ) {
            match self.inner.read(path, ReadHint::End)? {
                Some(Event::End) => {}
                _ => return Err(ModelError::mismatch(path, "end of one-member variant map")),
            }
        }
        release_frames(path, &mut self.inner, &mut self.frames)?;
        Ok(Event::End)
    }
}

impl<'de, R: ValueReader<'de> + DocumentStorage> ValueReader<'de> for ExternalEnumReader<R> {
    fn read(
        &mut self,
        path: &ModelPath<'_>,
        hint: ReadHint,
    ) -> Result<Option<Event<'de>>, ModelError> {
        if matches!(self.frames.last(), Some(ReadFrame::Unit)) {
            self.frames.pop();
            release_frames(path, &mut self.inner, &mut self.frames)?;
            return Ok(Some(Event::End));
        }
        let Some(event) = self.inner.read(path, hint)? else {
            return Ok(None);
        };
        if event == Event::End {
            return self.end(path).map(Some);
        }
        if let Some((variants, aliases)) = hint.shape().and_then(external_variants) {
            return self.variant(path, event, variants, aliases).map(Some);
        }
        if matches!(event, Event::Begin { .. }) {
            push_frame(path, &mut self.inner, &mut self.frames, ReadFrame::Plain)?;
        }
        Ok(Some(event))
    }
}
