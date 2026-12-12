// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::borrow::Cow;

use crate::{ModelError, ModelPath, Shape};

/// The source-independent shape of a calendar or clock value.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum TemporalKind {
    /// A date and time with a UTC offset.
    OffsetDateTime,
    /// A date and time without an offset.
    LocalDateTime,
    /// A date with no time or offset.
    LocalDate,
    /// A time with no date or offset.
    LocalTime,
}

/// An atomic model value. Text and bytes can point into input or own decoded
/// storage, for example after removing escapes. Text is always Unicode.
#[derive(Debug, PartialEq)]
#[non_exhaustive]
pub enum Scalar<'a> {
    /// A Boolean.
    Bool(bool),
    /// A signed integer, including the full signed 128-bit range.
    Signed(i128),
    /// An unsigned integer, including the full unsigned 128-bit range.
    Unsigned(u128),
    /// A single-precision IEEE float.
    Float32(f32),
    /// A double-precision IEEE float.
    Float64(f64),
    /// A single Unicode scalar value.
    Char(char),
    /// Unicode text.
    Text(Cow<'a, str>),
    /// Binary data without an assumed text encoding.
    Bytes(Cow<'a, [u8]>),
    /// Calendar or clock data with exact lexical precision.
    ///
    /// A mapping or codec validates the spelling it accepts. Local kinds never
    /// imply an offset, and a time alone never implies a date.
    Temporal {
        /// Which components the value carries.
        kind: TemporalKind,
        /// Exact text, including any fractional digits.
        text: Cow<'a, str>,
    },
    /// Unit, distinct from an absent optional value.
    Unit,
    /// An absent optional value.
    None,
}

/// Payload shape of an enum variant.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum VariantShape {
    /// No payload.
    Unit,
    /// One value.
    Newtype,
    /// Unnamed positional values.
    Tuple,
    /// Named fields.
    Record,
}

/// How a format adapter represents a selected enum variant.
///
/// Tag choices preserve the model's variant payload events. Adapters must
/// implement or refuse the selected representation, not silently substitute
/// one. An untagged reader must select a unique alternative or return a
/// typed error if it cannot determine one.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum EnumTag {
    /// The format's ordinary external variant tag, exchanged through
    /// [`Compound::Variant`] even when the description lists aliases.
    External,
    /// Place the tag among named payload fields or alone for a unit variant.
    Internal {
        /// The tag field name.
        tag: &'static str,
    },
    /// Place the tag and nested payload in separate fields.
    Adjacent {
        /// The tag field name.
        tag: &'static str,
        /// The nested payload field name.
        content: &'static str,
    },
    /// Carry only the selected variant's payload, with no wire tag.
    Untagged,
}

/// The kind of a compound value.
#[derive(Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum Compound<'a> {
    /// One present optional value.
    Some,
    /// A variable-length sequence of values.
    Sequence,
    /// Positional values of a model-defined arity.
    Tuple,
    /// Alternating keys and values. A key is itself a value, not field text.
    Map,
    /// Named fields, each immediately followed by its value.
    Record,
    /// One value with a distinct model type.
    Newtype,
    /// One selected enum variant and its fields.
    Variant {
        /// The variant's model name.
        name: Cow<'a, str>,
        /// The model's ordinal, when supplied by the producer.
        ordinal: Option<u32>,
        /// How to interpret members of the variant.
        shape: VariantShape,
    },
    /// A variant whose payload uses an explicit wire tag representation.
    TaggedVariant {
        /// The variant's model name.
        name: Cow<'a, str>,
        /// The model's ordinal, when supplied by the producer.
        ordinal: Option<u32>,
        /// How to interpret members of the variant.
        shape: VariantShape,
        /// The wire representation the adapter must implement.
        tag: EnumTag,
    },
}

/// One step of a model value.
///
/// A value is either a scalar or a compound opener followed by its members
/// and a matching end. Field names are used only in records. The item count,
/// when known, counts fields or key-value pairs rather than their events.
/// End of input is not an event and never closes a compound value.
#[derive(Debug, PartialEq)]
#[non_exhaustive]
pub enum Event<'a> {
    /// A complete atomic value.
    Scalar(Scalar<'a>),
    /// An opening compound boundary.
    Begin {
        /// The compound kind.
        kind: Compound<'a>,
        /// The exact member count if already known.
        members: Option<usize>,
    },
    /// A record field name.
    Field(Cow<'a, str>),
    /// Close the innermost open compound.
    End,
}

/// A format adapter that receives model value events.
pub trait ValueWriter {
    /// Write one event at its model position.
    ///
    /// # Errors
    /// Return a path-aware error when the format cannot represent the event or
    /// a destination refuses it. A streaming adapter may have written a prefix.
    fn write(&mut self, path: &ModelPath<'_>, event: Event<'_>) -> Result<(), ModelError>;

    /// Complete the output for one model value.
    ///
    /// # Errors
    /// Return a path-aware error if deferred layout or output fails.
    fn finish(&mut self, path: &ModelPath<'_>) -> Result<(), ModelError>;
}

/// The next position a model intends to read. A wire format can use this to
/// interpret an ambiguous value, such as an object serving as a map or record.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub enum ReadHint {
    /// No shape is requested, as when checking for trailing input.
    Any,
    /// Read a value of the specified shape, or the innermost compound's
    /// end when its members are exhausted.
    Value(Shape),
    /// In a record, read a field name or the record's end.
    Field,
    /// Read the compound's end.
    End,
}

impl ReadHint {
    pub(crate) const fn shape(self) -> Option<Shape> {
        if let Self::Value(shape) = self {
            Some(shape)
        } else {
            None
        }
    }
}

/// A format adapter that supplies model value events from borrowed input.
pub trait ValueReader<'de> {
    /// Read one event, or return no event at clean end of input.
    ///
    /// # Errors
    /// A truncation, format refusal or native reader failure uses the supplied
    /// model path. An unfinished compound is an error, not clean end of input.
    fn read(
        &mut self,
        path: &ModelPath<'_>,
        hint: ReadHint,
    ) -> Result<Option<Event<'de>>, ModelError>;
}

/// A mapping from an application value to format-independent model events.
pub trait Encode {
    /// Emit one complete model value. Borrowed events live only as long as
    /// the call to the writer.
    ///
    /// # Errors
    /// Return a path-aware mapping or writer error, retaining the native cause.
    fn encode(&self, path: &ModelPath<'_>, writer: &mut dyn ValueWriter) -> Result<(), ModelError>;
}

/// A mapping from model events to an application value that can borrow input.
pub trait Decode<'de>: Sized {
    /// Read exactly one complete value, without consuming a sibling value.
    ///
    /// # Errors
    /// Return a path-aware model mismatch or reader error.
    fn decode(path: &ModelPath<'_>, reader: &mut dyn ValueReader<'de>) -> Result<Self, ModelError>;
}
