// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Typed CBOR through the Lex reader and deterministic encoding primitives.
//!
//! Integers use the ordinary CBOR integer heads when possible and RFC 8949
//! bignum tags 2 and 3 otherwise. Other tags and unmodeled simple values are
//! refused. Text and bytes retain their distinct types, and definite strings
//! borrow the input. Typed keys use their own CBOR representations. Records
//! have text field names. Options use an array of zero or one element, unit
//! uses null, and newtypes are transparent. Enums use the external
//! representation of [`ExternalEnumWriter`]: a unit variant is its name as a
//! text string, and any other variant is a one-entry map from the variant name
//! to the payload.

use std::fmt;

use purrdf_lex::{
    allocation::{Memory, Resident, StorageError},
    cbor::{
        self as lex, BorrowedChildren, BorrowedEntries, BorrowedItem, CompoundIndex,
        StructuralItem, head,
    },
    json::{ErrorKind as NameError, MemberNames},
};

use crate::codec::push_resident;
use crate::{
    Codec, Compound, DocumentAccount, DocumentStorage, Event, ExternalEnumReader,
    ExternalEnumWriter, ModelError, ModelPath, ReadHint, Scalar, Shape, Sink, ValueReader,
    ValueWriter,
};

const POSITIVE_BIGNUM: u64 = 2;
const NEGATIVE_BIGNUM: u64 = 3;

/// CBOR adapter with a maximum wire nesting depth.
#[derive(Clone, Copy, Debug, Default)]
pub struct Cbor {
    limits: lex::Limits,
}

impl Cbor {
    /// Use the supplied Lex limits for input and output.
    #[must_use]
    pub const fn new(limits: lex::Limits) -> Self {
        Self { limits }
    }
}

impl Codec for Cbor {
    type Reader<'codec, 'de> = Reader<'de>;
    type Writer<'codec, 'out, S: Sink + ?Sized + 'out> = Writer<'out, S>;

    fn reader<'de>(&self, input: &'de [u8]) -> Result<Reader<'de>, ModelError> {
        Ok(Reader {
            events: ExternalEnumReader::new(Items {
                input,
                limits: self.limits,
                at: 0,
                index: None,
                frames: Vec::new(),
                pending: None,
                account: DocumentAccount::new(Resident),
            }),
        })
    }

    fn writer<'out, S: Sink + ?Sized + 'out>(
        &self,
        sink: &'out mut S,
    ) -> Result<Writer<'out, S>, ModelError> {
        Ok(Writer {
            events: ExternalEnumWriter::new(Definite {
                sink,
                maximum_depth: self.limits.max_depth,
                depth: 0,
                frames: Vec::new(),
                pieces: Vec::new(),
                arena: Vec::new(),
                wrote_root: false,
                account: DocumentAccount::new(Resident),
            }),
        })
    }
}

#[derive(Debug)]
enum ProjectionKind {
    Tag(u64),
    BignumPayload(u8),
    IntegerRange {
        negative: bool,
        argument: u128,
        cause: Option<std::num::TryFromIntError>,
    },
    WideInteger(Vec<u8>),
    FloatRange(u64),
    Simple(u8),
    DuplicateField,
    OptionArity,
}

impl fmt::Display for ProjectionKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Tag(tag) => write!(f, "unsupported CBOR tag {tag}"),
            Self::BignumPayload(_) => f.write_str("a CBOR bignum requires a byte string"),
            Self::IntegerRange { .. } | Self::WideInteger(_) => {
                f.write_str("CBOR integer exceeds the requested model range")
            }
            Self::FloatRange(_) => {
                f.write_str("CBOR float is not exactly representable at the requested width")
            }
            Self::Simple(_) => f.write_str("CBOR simple value has no model representation"),
            Self::DuplicateField => f.write_str("CBOR record repeats a field name"),
            Self::OptionArity => f.write_str("a CBOR option array has more than one element"),
        }
    }
}

impl thin_rust_error::StructuredError for ProjectionKind {
    thin_rust_error::error_visit! {
        Tag(tag) => "model-cbor-unsupported-tag" { "tag" => Unsigned(u128::from(*tag)) },
        BignumPayload(major) => "model-cbor-bignum-payload" { "major" => Unsigned(u128::from(*major)) },
        IntegerRange { negative, argument, cause } => "model-cbor-integer-range" {
            "negative" => Boolean(*negative), "argument" => Unsigned(*argument),
            "cause" => Value(cause.as_ref().map_or(thin_rust_error::ErrorValue::Absent, |cause| thin_rust_error::ErrorValue::Cause(cause)))
        },
        WideInteger(encoded) => "model-cbor-integer-range" { "encoded" => Bytes(encoded) },
        FloatRange(bits) => "model-cbor-float-range" { "value" => Value(thin_rust_error::ErrorValue::Float64Bits(*bits)), "bits" => Unsigned(32) },
        Simple(code) => "model-cbor-simple" { "code" => Unsigned(u128::from(*code)) },
        DuplicateField => "model-cbor-duplicate-field" {},
        OptionArity => "model-cbor-option-arity" {},
    }
}

#[derive(Debug)]
struct ProjectionError {
    at: usize,
    kind: ProjectionKind,
}

impl fmt::Display for ProjectionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CBOR byte {}: {}", self.at, self.kind)
    }
}

impl std::error::Error for ProjectionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match &self.kind {
            ProjectionKind::IntegerRange {
                cause: Some(cause), ..
            } => Some(cause),
            _ => None,
        }
    }
}

impl thin_rust_error::StructuredError for ProjectionError {
    thin_rust_error::error_visit! {
        @record self { at, kind } => "model-cbor-item" {
            "offset" => ByteCount(self.at as u128),
            "kind" => Cause(&self.kind),
        }
    }
}

enum InputFrame<'de> {
    Array(BorrowedChildren<'de>),
    Record(BorrowedEntries<'de>, MemberNames<'de, 4>),
    Map(BorrowedEntries<'de>, Option<BorrowedItem<'de>>),
    Wrapper,
}

/// Source-backed typed CBOR event reader.
pub struct Reader<'de> {
    events: ExternalEnumReader<Items<'de>>,
}

purrdf_hash::debug_non_exhaustive!(Reader<'_> { events });

impl<'de> ValueReader<'de> for Reader<'de> {
    fn read(
        &mut self,
        path: &ModelPath<'_>,
        hint: ReadHint,
    ) -> Result<Option<Event<'de>>, ModelError> {
        self.events.read(path, hint)
    }
}

struct Items<'de> {
    input: &'de [u8],
    limits: lex::Limits,
    at: usize,
    index: Option<CompoundIndex<'de>>,
    frames: Vec<InputFrame<'de>>,
    pending: Option<BorrowedItem<'de>>,
    account: DocumentAccount<Resident>,
}

impl DocumentStorage for Items<'_> {
    type Admission = Resident;

    fn document_memory<T, E>(
        &mut self,
        body: impl FnOnce(&mut Memory<'_, Resident>) -> Result<T, E>,
    ) -> Result<T, E> {
        self.account.document_memory(body)
    }
}

purrdf_hash::debug_non_exhaustive!(Items<'_> { limits, at });

impl<'de> Items<'de> {
    fn refuse(
        &self,
        path: &ModelPath<'_>,
        raw: BorrowedItem<'_>,
        kind: ProjectionKind,
    ) -> ModelError {
        let at = raw.encoded().as_ptr() as usize - self.input.as_ptr() as usize;
        ModelError::malformed(
            path,
            "representable CBOR model item",
            ProjectionError { at, kind },
        )
    }

    fn push(&mut self, path: &ModelPath<'_>, frame: InputFrame<'de>) -> Result<(), ModelError> {
        push_resident(path, &mut self.frames, frame)
    }

    #[cold]
    fn wide_integer(&self, path: &ModelPath<'_>, raw: BorrowedItem<'_>) -> ModelError {
        let mut encoded = Vec::new();
        if let Err(cause) = Memory::new(&mut Resident).reserve(&mut encoded, raw.encoded().len()) {
            return ModelError::storage(path, cause);
        }
        encoded.extend_from_slice(raw.encoded());
        self.refuse(path, raw, ProjectionKind::WideInteger(encoded))
    }

    fn word(
        &self,
        path: &ModelPath<'_>,
        raw: BorrowedItem<'_>,
        shape: Option<Shape>,
    ) -> Result<Scalar<'de>, ModelError> {
        let major = raw.major();
        let mut bytes = raw.encoded();
        let (negative, argument) = if let Some((tag, child)) = raw.tag() {
            if !matches!(tag, POSITIVE_BIGNUM | NEGATIVE_BIGNUM) {
                return Err(self.refuse(path, raw, ProjectionKind::Tag(tag)));
            }
            let chunks = child.byte_chunks().ok_or_else(|| {
                self.refuse(path, child, ProjectionKind::BignumPayload(child.major()))
            })?;
            let mut value = 0_u128;
            for byte in chunks.flatten() {
                value = value
                    .checked_mul(256)
                    .and_then(|value| value.checked_add(u128::from(*byte)))
                    .ok_or_else(|| self.wide_integer(path, raw))?;
            }
            (tag == NEGATIVE_BIGNUM, value)
        } else {
            let argument = head::read_argument(&mut bytes, major)
                .ok_or_else(|| self.wide_integer(path, raw))?;
            (major == head::NEGATIVE, u128::from(argument))
        };

        let range = |cause| {
            self.refuse(
                path,
                raw,
                ProjectionKind::IntegerRange {
                    negative,
                    argument,
                    cause,
                },
            )
        };
        if matches!(shape, Some(Shape::Unsigned(_))) && negative {
            return Err(range(None));
        }
        if negative || matches!(shape, Some(Shape::Signed(_))) {
            let value = i128::try_from(argument).map_err(|cause| range(Some(cause)))?;
            return Ok(Scalar::Signed(if negative { !value } else { value }));
        }
        Ok(Scalar::Unsigned(argument))
    }

    fn scalar(
        &self,
        path: &ModelPath<'_>,
        item: BorrowedItem<'de>,
        shape: Option<Shape>,
    ) -> Result<Scalar<'de>, ModelError> {
        let fault = |cause| ModelError::malformed(path, "CBOR string", cause);
        match item.major() {
            head::UNSIGNED | head::NEGATIVE | head::TAG => self.word(path, item, shape),
            head::TEXT => {
                let text = item
                    .text()
                    .map_err(fault)?
                    .ok_or_else(|| ModelError::mismatch(path, "CBOR text"))?;
                if matches!(shape, Some(Shape::Char)) {
                    let mut chars = text.chars();
                    return match (chars.next(), chars.next()) {
                        (Some(value), None) => Ok(Scalar::Char(value)),
                        _ => Err(ModelError::mismatch(path, "one Unicode scalar")),
                    };
                }
                Ok(Scalar::Text(text))
            }
            head::BYTES => item
                .bytes()
                .map_err(fault)?
                .map(Scalar::Bytes)
                .ok_or_else(|| ModelError::mismatch(path, "CBOR bytes")),
            head::SIMPLE => {
                let value = StructuralItem::from(item);
                if let Some(bits) = value.float_bits() {
                    if matches!(shape, Some(Shape::Float32)) {
                        return value.exact_float32().map(Scalar::Float32).ok_or_else(|| {
                            self.refuse(path, item, ProjectionKind::FloatRange(bits))
                        });
                    }
                    return Ok(Scalar::Float64(f64::from_bits(bits)));
                }
                match item.encoded() {
                    [0xf4] => Ok(Scalar::Bool(false)),
                    [0xf5] => Ok(Scalar::Bool(true)),
                    [0xf6] => Ok(Scalar::Unit),
                    [byte] => Err(self.refuse(path, item, ProjectionKind::Simple(byte & 31))),
                    [_, code] => Err(self.refuse(path, item, ProjectionKind::Simple(*code))),
                    _ => {
                        unreachable!("an admitted non-float simple item occupies one or two bytes")
                    }
                }
            }
            _ => Err(ModelError::mismatch(path, "CBOR scalar")),
        }
    }

    fn record_key(
        &mut self,
        path: &ModelPath<'_>,
        raw: BorrowedItem<'de>,
    ) -> Result<Event<'de>, ModelError> {
        let text = raw
            .text()
            .map_err(|cause| ModelError::malformed(path, "CBOR field name", cause))?
            .ok_or_else(|| ModelError::mismatch(path, "CBOR text field name"))?;
        let at = path.key(&text);
        let Some(InputFrame::Record(_, fields)) = self.frames.last_mut() else {
            return Err(ModelError::mismatch(path, "CBOR record frame"));
        };
        let mut resident = Resident;
        let mut memory = Memory::resume(&mut resident, fields.table_storage_bytes());
        let offset = raw.encoded().as_ptr() as usize - self.input.as_ptr() as usize;
        fields
            .remember(&text, offset, &mut memory)
            .map_err(|error| match error.kind() {
                NameError::DuplicateMember => self.refuse(&at, raw, ProjectionKind::DuplicateField),
                NameError::Storage(cause) => ModelError::storage(&at, cause),
                _ => ModelError::malformed(&at, "CBOR field name", error),
            })?;
        Ok(Event::Field(text))
    }

    fn item(
        &mut self,
        path: &ModelPath<'_>,
        raw: BorrowedItem<'de>,
        shape: Option<Shape>,
    ) -> Result<Event<'de>, ModelError> {
        if matches!(shape, Some(Shape::Newtype(_) | Shape::MappedNewtype(_))) {
            self.push(path, InputFrame::Wrapper)?;
            self.pending = Some(raw);
            return Ok(Event::Begin {
                kind: Compound::Newtype,
                members: Some(1),
            });
        }
        if let Some(mut array) = raw.array() {
            let kind = match shape {
                Some(Shape::Option(_)) => {
                    let fault = |cause| ModelError::malformed(path, "CBOR option", cause);
                    let index = self
                        .index
                        .as_ref()
                        .expect("every projected item belongs to the root index");
                    let Some(child) = index.next_child(&mut array).transpose().map_err(fault)?
                    else {
                        return Ok(Event::Scalar(Scalar::None));
                    };
                    if index
                        .next_child(&mut array)
                        .transpose()
                        .map_err(fault)?
                        .is_some()
                    {
                        return Err(self.refuse(path, raw, ProjectionKind::OptionArity));
                    }
                    self.push(path, InputFrame::Wrapper)?;
                    self.pending = Some(child);
                    return Ok(Event::Begin {
                        kind: Compound::Some,
                        members: Some(1),
                    });
                }
                Some(Shape::Tuple(_) | Shape::MappedTuple(_)) => Compound::Tuple,
                _ => Compound::Sequence,
            };
            self.push(path, InputFrame::Array(array))?;
            return Ok(Event::Begin {
                kind,
                members: None,
            });
        }
        if let Some(entries) = raw.map() {
            let (frame, kind) = if matches!(shape, Some(Shape::Map { .. })) {
                (InputFrame::Map(entries, None), Compound::Map)
            } else {
                (
                    InputFrame::Record(entries, MemberNames::default()),
                    Compound::Record,
                )
            };
            self.push(path, frame)?;
            return Ok(Event::Begin {
                kind,
                members: None,
            });
        }
        self.scalar(path, raw, shape).map(Event::Scalar)
    }
}

impl<'de> ValueReader<'de> for Items<'de> {
    fn read(
        &mut self,
        path: &ModelPath<'_>,
        hint: ReadHint,
    ) -> Result<Option<Event<'de>>, ModelError> {
        let shape = hint.shape();
        let fault = |cause| ModelError::malformed(path, "CBOR value", cause);
        if let Some(item) = self.pending.take() {
            return self.item(path, item, shape).map(Some);
        }
        if self.frames.is_empty() {
            if self.at == self.input.len() {
                return Ok(None);
            }
            if self.at != 0 {
                return Err(ModelError::trailing_input(path));
            }
            let index = CompoundIndex::prefix(self.input, self.limits).map_err(fault)?;
            let item = index.item();
            self.at = item.encoded().len();
            self.index = Some(index);
            return self.item(path, item, shape).map(Some);
        }
        let index = self
            .index
            .as_ref()
            .expect("open frames belong to the root index");
        match self.frames.last_mut() {
            Some(InputFrame::Array(children)) => {
                if let Some(item) = index.next_child(children).transpose().map_err(fault)? {
                    return self.item(path, item, shape).map(Some);
                }
            }
            Some(InputFrame::Record(entries, _)) => {
                if let Some((key, value)) = index.next_entry(entries).transpose().map_err(fault)? {
                    self.pending = Some(value);
                    return self.record_key(path, key).map(Some);
                }
            }
            Some(InputFrame::Map(entries, next_value)) => {
                if let Some(value) = next_value.take() {
                    return self.item(path, value, shape).map(Some);
                }
                if let Some((key, value)) = index.next_entry(entries).transpose().map_err(fault)? {
                    *next_value = Some(value);
                    return self.item(path, key, shape).map(Some);
                }
            }
            Some(InputFrame::Wrapper) | None => {}
        }
        self.frames.pop();
        Ok(Some(Event::End))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Array,
    Record,
    Map,
    Some,
    Newtype,
}

impl Kind {
    const fn uses_wire_depth(self) -> bool {
        !matches!(self, Self::Newtype)
    }
}

struct OutputFrame {
    kind: Kind,
    expected: Option<usize>,
    parts: Vec<Part>,
}

/// An encoded item whose arena ranges are linked in wire order.
#[derive(Clone, Copy)]
struct Part {
    first: usize,
    last: usize,
    len: usize,
}

struct Piece {
    bytes: std::ops::Range<usize>,
    next: Option<usize>,
}

/// Definite-length writer with bytewise deterministic key ordering.
pub struct Writer<'out, S: ?Sized> {
    events: ExternalEnumWriter<Definite<'out, S>>,
}

purrdf_hash::debug_non_exhaustive!(['out, S: ?Sized] Writer<'out, S> { events });

impl<S: Sink + ?Sized> ValueWriter for Writer<'_, S> {
    fn write(&mut self, path: &ModelPath<'_>, event: Event<'_>) -> Result<(), ModelError> {
        self.events.write(path, event)
    }

    fn finish(&mut self, path: &ModelPath<'_>) -> Result<(), ModelError> {
        self.events.finish(path)
    }
}

struct Definite<'out, S: ?Sized> {
    sink: &'out mut S,
    maximum_depth: usize,
    depth: usize,
    frames: Vec<OutputFrame>,
    pieces: Vec<Piece>,
    arena: Vec<u8>,
    wrote_root: bool,
    account: DocumentAccount<Resident>,
}

impl<S: ?Sized> DocumentStorage for Definite<'_, S> {
    type Admission = Resident;

    fn document_memory<T, E>(
        &mut self,
        body: impl FnOnce(&mut Memory<'_, Resident>) -> Result<T, E>,
    ) -> Result<T, E> {
        self.account.document_memory(body)
    }
}

purrdf_hash::debug_non_exhaustive!(['out, S: ?Sized] Definite<'out, S> { depth, maximum_depth });

fn append(path: &ModelPath<'_>, out: &mut Vec<u8>, bytes: &[u8]) -> Result<(), ModelError> {
    let required = out
        .len()
        .checked_add(bytes.len())
        .ok_or_else(|| ModelError::storage(path, StorageError::SizeOverflow))?;
    if required > out.capacity() {
        Memory::resume(&mut Resident, out.capacity())
            .reserve(out, required.max(out.capacity().saturating_mul(2)))
            .map_err(|cause| ModelError::storage(path, cause))?;
    }
    out.extend_from_slice(bytes);
    Ok(())
}

fn head_bytes(
    path: &ModelPath<'_>,
    out: &mut Vec<u8>,
    major: u8,
    argument: u64,
) -> Result<(), ModelError> {
    head::with_encoded_head(major, argument, |header| append(path, out, header))
}

fn string(
    path: &ModelPath<'_>,
    out: &mut Vec<u8>,
    major: u8,
    bytes: &[u8],
) -> Result<(), ModelError> {
    head_bytes(path, out, major, bytes.len() as u64)?;
    append(path, out, bytes)
}

impl<S: Sink + ?Sized> Definite<'_, S> {
    fn check_depth(&self, path: &ModelPath<'_>) -> Result<(), ModelError> {
        if self.depth == self.maximum_depth {
            return Err(ModelError::detailed(
                path,
                "CBOR value within the nesting limit",
                crate::Detail::Depth {
                    limit: self.maximum_depth,
                    attempted: self.depth as u128 + 1,
                },
            ));
        }
        Ok(())
    }

    fn integer(
        &mut self,
        path: &ModelPath<'_>,
        negative: bool,
        argument: u128,
    ) -> Result<(), ModelError> {
        if let Ok(argument) = u64::try_from(argument) {
            let major = if negative {
                head::NEGATIVE
            } else {
                head::UNSIGNED
            };
            return head_bytes(path, &mut self.arena, major, argument);
        }
        // The tag is an item and its byte string is one more level.
        if self.depth + 1 >= self.maximum_depth {
            return Err(ModelError::detailed(
                path,
                "CBOR value within the nesting limit",
                crate::Detail::Depth {
                    limit: self.maximum_depth,
                    attempted: self.depth as u128 + 2,
                },
            ));
        }
        let tag = if negative {
            NEGATIVE_BIGNUM
        } else {
            POSITIVE_BIGNUM
        };
        head_bytes(path, &mut self.arena, head::TAG, tag)?;
        let bytes = argument.to_be_bytes();
        let start = (argument.leading_zeros() / 8) as usize;
        string(path, &mut self.arena, head::BYTES, &bytes[start..])
    }

    fn value(&mut self, path: &ModelPath<'_>, part: Part, field: bool) -> Result<(), ModelError> {
        if let Some(parent) = self.frames.last_mut() {
            if field != (parent.kind == Kind::Record && parent.parts.len().is_multiple_of(2)) {
                return Err(ModelError::mismatch(
                    path,
                    "CBOR record field followed by a value",
                ));
            }
            return push_resident(path, &mut parent.parts, part);
        }
        if field || self.wrote_root {
            return Err(ModelError::mismatch(path, "one CBOR root value"));
        }
        let bytes = if part.first == part.last {
            std::mem::take(&mut self.arena)
        } else {
            let mut bytes = Vec::new();
            Memory::new(&mut Resident)
                .reserve(&mut bytes, part.len)
                .map_err(|cause| ModelError::storage(path, cause))?;
            for chunk in self.chunks(part) {
                bytes.extend_from_slice(chunk);
            }
            bytes
        };
        self.pieces = Vec::new();
        self.arena = Vec::new();
        self.sink
            .write_all_bytes(&bytes)
            .map_err(|cause| ModelError::sink(path, cause))?;
        self.wrote_root = true;
        Ok(())
    }

    fn piece(&mut self, path: &ModelPath<'_>, start: usize) -> Result<Part, ModelError> {
        let id = self.pieces.len();
        let bytes = start..self.arena.len();
        let len = bytes.len();
        push_resident(path, &mut self.pieces, Piece { bytes, next: None })?;
        Ok(Part {
            first: id,
            last: id,
            len,
        })
    }

    fn chunks(&self, part: Part) -> impl Iterator<Item = &[u8]> {
        let mut next = Some(part.first);
        std::iter::from_fn(move || {
            let id = next?;
            let piece = &self.pieces[id];
            next = if id == part.last { None } else { piece.next };
            Some(&self.arena[piece.bytes.clone()])
        })
    }

    fn joined(
        &mut self,
        path: &ModelPath<'_>,
        prefix: usize,
        children: Vec<Part>,
    ) -> Result<Part, ModelError> {
        let mut part = self.piece(path, prefix)?;
        for child in children {
            part.len = part
                .len
                .checked_add(child.len)
                .ok_or_else(|| ModelError::storage(path, StorageError::SizeOverflow))?;
            self.pieces[part.last].next = Some(child.first);
            part.last = child.last;
        }
        Ok(part)
    }

    fn scalar(&mut self, path: &ModelPath<'_>, value: Scalar<'_>) -> Result<(), ModelError> {
        self.check_depth(path)?;
        let start = self.arena.len();
        match value {
            Scalar::Bool(value) => {
                head_bytes(
                    path,
                    &mut self.arena,
                    head::SIMPLE,
                    if value { 21 } else { 20 },
                )?;
            }
            Scalar::Unit => head_bytes(path, &mut self.arena, head::SIMPLE, 22)?,
            Scalar::None => {
                head_bytes(path, &mut self.arena, head::ARRAY, 0)?;
            }
            Scalar::Unsigned(value) => self.integer(path, false, value)?,
            Scalar::Signed(value) => {
                let negative = value < 0;
                let argument = if negative { !value } else { value };
                self.integer(path, negative, argument.unsigned_abs())?;
            }
            Scalar::Text(text) => string(path, &mut self.arena, head::TEXT, text.as_bytes())?,
            Scalar::Char(ch) => string(
                path,
                &mut self.arena,
                head::TEXT,
                ch.encode_utf8(&mut [0; 4]).as_bytes(),
            )?,
            Scalar::Bytes(value) => string(path, &mut self.arena, head::BYTES, &value)?,
            Scalar::Temporal { .. } => {
                return Err(ModelError::mismatch(
                    path,
                    "explicit CBOR representation for temporal values",
                ));
            }
            Scalar::Float32(value) => {
                lex::with_encoded_float32(value, |item| append(path, &mut self.arena, item))?;
            }
            Scalar::Float64(value) => {
                lex::with_encoded_float(value, |item| append(path, &mut self.arena, item))?;
            }
        }
        let part = self.piece(path, start)?;
        self.value(path, part, false)
    }

    fn compound(&mut self, path: &ModelPath<'_>, mut frame: OutputFrame) -> Result<(), ModelError> {
        if frame.kind.uses_wire_depth() {
            self.depth -= 1;
        }
        let start = self.arena.len();
        match frame.kind {
            Kind::Array | Kind::Some => {
                let count = frame.parts.len();
                verify_members(
                    path,
                    count,
                    if frame.kind == Kind::Some {
                        Some(1)
                    } else {
                        frame.expected
                    },
                )?;
                head_bytes(path, &mut self.arena, head::ARRAY, count as u64)?;
            }
            Kind::Map | Kind::Record => {
                let (pairs, dangling) = frame.parts.as_chunks_mut::<2>();
                if !dangling.is_empty() {
                    return Err(ModelError::mismatch(
                        path,
                        "CBOR map key followed by a value",
                    ));
                }
                verify_members(path, pairs.len(), frame.expected)?;
                let compare = |a: &[Part; 2], b: &[Part; 2]| {
                    self.chunks(a[0]).flatten().cmp(self.chunks(b[0]).flatten())
                };
                lex::sort_encoded_map_keys_by(pairs, compare).map_err(|cause| {
                    ModelError::malformed(path, "deterministic CBOR map", cause)
                })?;
                if pairs
                    .windows(2)
                    .any(|pair| compare(&pair[0], &pair[1]).is_eq())
                {
                    return Err(ModelError::mismatch(path, "distinct CBOR map keys"));
                }
                head_bytes(path, &mut self.arena, head::MAP, pairs.len() as u64)?;
            }
            Kind::Newtype => {
                verify_members(path, frame.parts.len(), Some(1))?;
                let body = frame
                    .parts
                    .pop()
                    .ok_or_else(|| ModelError::mismatch(path, "one CBOR newtype member"))?;
                return self.value(path, body, false);
            }
        }
        let part = self.joined(path, start, frame.parts)?;
        self.value(path, part, false)
    }
}

fn verify_members(
    path: &ModelPath<'_>,
    count: usize,
    expected: Option<usize>,
) -> Result<(), ModelError> {
    if let Some(declared) = expected
        && declared != count
    {
        return Err(ModelError::detailed(
            path,
            "complete CBOR compound",
            crate::Detail::Count {
                declared,
                actual: count,
            },
        ));
    }
    Ok(())
}

impl<S: Sink + ?Sized> ValueWriter for Definite<'_, S> {
    fn write(&mut self, path: &ModelPath<'_>, event: Event<'_>) -> Result<(), ModelError> {
        match event {
            Event::Scalar(value) => self.scalar(path, value),
            Event::Field(name) => {
                let start = self.arena.len();
                string(path, &mut self.arena, head::TEXT, name.as_bytes())?;
                let part = self.piece(path, start)?;
                self.value(path, part, true)
            }
            Event::Begin { kind, members } => {
                let kind = match kind {
                    Compound::Sequence | Compound::Tuple => Kind::Array,
                    Compound::Map => Kind::Map,
                    Compound::Record => Kind::Record,
                    Compound::Some => Kind::Some,
                    Compound::Newtype => Kind::Newtype,
                    Compound::Variant { .. } | Compound::TaggedVariant { .. } => {
                        return Err(ModelError::mismatch(path, "external enum representation"));
                    }
                };
                if kind.uses_wire_depth() {
                    self.check_depth(path)?;
                    self.depth += 1;
                }
                push_resident(
                    path,
                    &mut self.frames,
                    OutputFrame {
                        kind,
                        expected: members,
                        parts: Vec::new(),
                    },
                )
            }
            Event::End => {
                let frame = self
                    .frames
                    .pop()
                    .ok_or_else(|| ModelError::mismatch(path, "open CBOR compound"))?;
                self.compound(path, frame)
            }
        }
    }

    fn finish(&mut self, path: &ModelPath<'_>) -> Result<(), ModelError> {
        if self.wrote_root && self.frames.is_empty() {
            Ok(())
        } else {
            Err(ModelError::mismatch(path, "complete CBOR value"))
        }
    }
}
