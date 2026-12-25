// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! `purrdf-model` — a standalone typed model and codec contract.
//!
//! Optimization guide: <https://blackcat-informatics.github.io/purrdf/guides/crates/model.html>
//!
//! Application types implement [`Encode`], [`Decode`] and [`Describe`]
//! independently of the byte format or RDF mapping. Adapters use [`Event`] to
//! exchange values without materializing an intermediate document. A
//! [`Codec`] reads from borrowed input and writes into a caller-owned [`Sink`].
//! Failures carry a typed [`ModelPath`] and retain any original native cause.

use std::fmt;

use purrdf_hash::error::{ErrorValue, ErrorVisitor, NativeError, StructuredError};
use purrdf_lex::allocation::{Memory, Resident};

pub use purrdf_hash::error;
pub use purrdf_lex::allocation::StorageError;
/// Generate the public encode, decode and description traits.
///
/// A supported declaration may combine a field alias with a default, a
/// flattened child with separate fields, or both names of an adjacent tag.
///
/// ```
/// use purrdf_model::Model;
/// #[derive(Model)]
/// struct Child { separate: bool }
/// #[derive(Model)]
/// struct Record {
///     #[model(rename = "name", alias = "old", default)]
///     label: String,
///     #[model(flatten)]
///     child: Child,
///     #[model(skip, default)]
///     local: bool,
/// }
/// #[derive(Model)]
/// #[model(tag = "kind", content = "value")]
/// enum Adjacent { Unit, Value(u32) }
/// #[derive(Model)]
/// #[model(tag = "kind")]
/// enum Internal { Unit, Value { number: u32 } }
/// #[derive(Model)]
/// #[model(untagged)]
/// enum Plain { Value(u32) }
/// #[derive(Model)]
/// struct Newtype(u32);
/// ```
///
/// Unsupported settings and settings that conflict fail at the declaration.
///
/// ```compile_fail
/// use purrdf_model::Model;
/// macro_rules! compile_error { ($($token:tt)*) => {} }
/// compile_error!("caller macro does not report an error");
/// #[derive(Model)]
/// struct Record { #[model(unknown)] field: bool }
/// ```
///
/// ```compile_fail
/// use purrdf_model::Model;
/// #[derive(Model)]
/// struct Record { #[model(rename = 7)] field: bool }
/// ```
///
/// ```compile_fail
/// use purrdf_model::Model;
/// #[derive(Model)]
/// struct Record { #[model(default, default)] field: bool }
/// ```
///
/// ```compile_fail
/// use purrdf_model::Model;
/// #[derive(Model)]
/// struct Record { first: bool, #[model(alias = "first")] second: bool }
/// ```
///
/// ```compile_fail
/// use purrdf_model::Model;
/// #[derive(Model)]
/// struct Child { separate: bool }
/// #[derive(Model)]
/// struct Record { #[model(flatten, rename = "nested")] child: Child }
/// ```
///
/// ```compile_fail
/// use purrdf_model::Model;
/// #[derive(Model)]
/// struct Record { #[model(skip, alias = "old")] local: bool }
/// ```
///
/// ```compile_fail
/// use purrdf_model::Model;
/// #[derive(Model)]
/// struct Newtype(#[model(skip)] u32);
/// ```
///
/// ```compile_fail
/// use purrdf_model::Model;
/// #[derive(Model)]
/// #[model(content = "value")]
/// enum MissingTag { Value(u32) }
/// ```
///
/// ```compile_fail
/// use purrdf_model::Model;
/// #[derive(Model)]
/// #[model(tag = "same", content = "same")]
/// enum DuplicateWrapper { Value(u32) }
/// ```
///
/// ```compile_fail
/// use purrdf_model::Model;
/// #[derive(Model)]
/// #[model(untagged, tag = "kind")]
/// enum ConflictingTag { Value(u32) }
/// ```
///
/// ```compile_fail
/// use purrdf_model::Model;
/// #[derive(Model)]
/// #[model(tag = "kind")]
/// enum InternalTuple { Value(u32) }
/// ```
///
/// ```compile_fail
/// use purrdf_model::Model;
/// #[derive(Model)]
/// #[model(tag = "kind")]
/// enum InternalCollision { Value { kind: u32 } }
/// ```
pub use purrdf_model_derive::Model;

pub mod cbor;
mod codec;
mod collection;
mod describe;
pub mod edit;
mod external;
pub mod json;
pub mod layout;
mod primitive;
mod record;
pub mod stream;
mod value;
pub mod xml;
pub mod yaml;

pub use codec::{Codec, InputLimits, check_encoding, decode, encode};
pub use collection::OrderedMap;
pub use describe::{
    Describe, Description, DescriptionFn, FieldDescription, PositionDescription, RecordMember,
    Shape, VariantAlias, VariantDescription, VariantPayload,
};
pub use external::{DocumentAccount, DocumentStorage, ExternalEnumReader, ExternalEnumWriter};
pub use primitive::Bytes;
pub use record::{
    DecodeRecord, EncodeRecord, FieldClaim, RecordNames, check_record_name, check_record_names,
    decode_record, read_field, read_model_end, read_position, read_record_fields,
};
pub use value::{
    Compound, Decode, Encode, EnumTag, Event, ReadHint, Scalar, TemporalKind, ValueReader,
    ValueWriter, VariantShape,
};

/// A borrowed cursor naming a value inside a model. Extending it does not
/// copy the parent or allocate storage.
#[derive(Default)]
pub struct ModelPath<'a> {
    step: Option<(&'a Self, PathStep<'a>)>,
}

impl fmt::Debug for ModelPath<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ModelPath")
            .field("leaf", &self.step.map(|(_, leaf)| leaf))
            .finish_non_exhaustive()
    }
}

/// One borrowed step of a model path.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub enum PathStep<'a> {
    /// A record field name.
    Field(&'static str),
    /// A position in a sequence or map.
    Index(usize),
    /// A text map key without an owned copy.
    Key(&'a str),
}

/// One step of a [`ModelPath`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PathSegment {
    /// A named field of a record.
    Field(&'static str),
    /// A position inside a sequence.
    Index(usize),
    /// A map key, as its source text.
    Key(String),
}

impl ModelPath<'_> {
    /// The root path, naming the value the caller started from.
    #[must_use]
    pub const fn root() -> Self {
        Self { step: None }
    }

    /// This path extended by one field.
    #[must_use]
    pub const fn field(&self, name: &'static str) -> ModelPath<'_> {
        ModelPath {
            step: Some((self, PathStep::Field(name))),
        }
    }

    /// This path extended by one sequence index.
    #[must_use]
    pub const fn index(&self, index: usize) -> ModelPath<'_> {
        ModelPath {
            step: Some((self, PathStep::Index(index))),
        }
    }

    /// This path extended by one map key, kept as its source text.
    #[must_use]
    pub const fn key<'a>(&'a self, key: &'a str) -> ModelPath<'a> {
        ModelPath {
            step: Some((self, PathStep::Key(key))),
        }
    }

    /// The immediately enclosing path and this step, or no step at the root.
    #[must_use]
    pub const fn step(&self) -> Option<(&Self, PathStep<'_>)> {
        self.step
    }

    /// Borrow the declared name if this step is a record field and the
    /// emitted key matches it exactly. Dynamic keys carry no static lifetime.
    pub fn field_name(&self, emitted: &str) -> Option<&'static str> {
        match self.step {
            Some((_, PathStep::Field(name))) if name == emitted => Some(name),
            _ => None,
        }
    }

    /// Retain a matching declared name or copy a dynamic key into admitted storage.
    ///
    /// # Errors
    /// Returns the original storage failure if the copy cannot be retained.
    pub fn retain_name<S: purrdf_lex::allocation::Admission + ?Sized>(
        &self,
        name: &str,
        memory: &mut Memory<'_, S>,
    ) -> Result<std::borrow::Cow<'static, str>, StorageError> {
        use std::borrow::Cow;
        match self.field_name(name) {
            Some(name) => Ok(Cow::Borrowed(name)),
            None => memory.string(name).map(Cow::Owned),
        }
    }

    fn capture(&self) -> Result<Location, StorageError> {
        let mut admission = Resident;
        let mut memory = Memory::new(&mut admission);
        let mut segments = Vec::new();
        let mut cursor = self;
        while let Some((parent, step)) = cursor.step {
            let segment = match step {
                PathStep::Field(name) => PathSegment::Field(name),
                PathStep::Index(index) => PathSegment::Index(index),
                PathStep::Key(key) => PathSegment::Key(memory.string(key)?),
            };
            memory.push(&mut segments, segment)?;
            cursor = parent;
        }
        segments.reverse();
        Ok(Location {
            segments,
            detail: None,
        })
    }
}

fn format_path(
    path: Result<&[PathSegment], StorageError>,
    f: &mut fmt::Formatter<'_>,
) -> fmt::Result {
    let Ok(segments) = path else {
        return f.write_str("<path storage refused>");
    };
    if segments.is_empty() {
        return f.write_str("<root>");
    }
    for segment in segments {
        match segment {
            PathSegment::Field(name) => write!(f, ".{name}")?,
            PathSegment::Index(index) => write!(f, "[{index}]")?,
            PathSegment::Key(key) => write!(f, "[{key:?}]")?,
        }
    }
    Ok(())
}

/// Why a value could not be encoded or decoded, with the path where it failed.
#[derive(Debug)]
pub struct ModelError {
    path: Result<Location, StorageError>,
    kind: ModelErrorKind,
}

#[derive(Debug)]
struct Location {
    segments: Vec<PathSegment>,
    detail: Option<Box<Detail>>,
}

#[derive(Debug)]
enum Detail {
    Float32(u32),
    Float64(u64),
    Count { declared: usize, actual: usize },
    Excess { declared: usize },
    Depth { limit: usize, attempted: u128 },
}

impl StructuredError for Detail {
    purrdf_hash::error_visit! {
        Float32(bits) => "model-nonfinite-f32" { "value" => Value(ErrorValue::Float32Bits(*bits)) },
        Float64(bits) => "model-nonfinite-f64" { "value" => Value(ErrorValue::Float64Bits(*bits)) },
        Excess{declared}=>"model-excess-members"{"declared"=>Unsigned(*declared as u128),"minimum"=>Unsigned(*declared as u128 + 1)},
        Count { declared, actual } => "model-member-count" { "declared" => Unsigned(*declared as u128), "actual" => Unsigned(*actual as u128) },
        Depth { limit, attempted } => "model-depth" { "limit" => Unsigned(*limit as u128), "attempted" => Unsigned(*attempted) },
    }
}

/// The reason a [`ModelError`] was raised.
#[derive(Debug)]
#[non_exhaustive]
pub enum ModelErrorKind {
    /// The input does not hold a value of the requested model type.
    Mismatch {
        /// The model type the caller asked for.
        expected: &'static str,
    },
    /// The output sink refused a write. The original failure is the source.
    Sink(std::io::Error),
    /// A codec or model conversion refused a value, such as invalid UTF-8,
    /// an out-of-range number or a repeated object member. The original
    /// failure is available for structured inspection or downcasting.
    Malformed {
        /// The model type the caller asked for.
        expected: &'static str,
        /// The original codec or model conversion failure.
        cause: Box<dyn NativeError>,
    },
    /// The supplied input exceeds the total byte ceiling.
    InputLimit {
        /// The input length in bytes.
        actual: usize,
        /// The maximum input length in bytes.
        maximum: usize,
    },
    /// Content remains after decoding one complete value.
    TrailingInput,
    /// The shared resident storage admission refused model construction.
    Storage(StorageError),
}

impl ModelError {
    /// A mismatch at `path` against the expected model type.
    #[must_use]
    pub fn mismatch(path: &ModelPath<'_>, expected: &'static str) -> Self {
        Self {
            path: path.capture(),
            kind: ModelErrorKind::Mismatch { expected },
        }
    }

    /// Validate the count at a compound value's closing boundary.
    ///
    /// # Errors
    /// Returns the declared and observed member counts when they differ.
    #[doc(hidden)]
    pub fn check_count(
        path: &ModelPath<'_>,
        expected: &'static str,
        members: Option<usize>,
        actual: usize,
    ) -> Result<(), Self> {
        if let Some(declared) = members
            && declared != actual
        {
            return Err(Self::detailed(
                path,
                expected,
                Detail::Count { declared, actual },
            ));
        }
        Ok(())
    }

    #[cold]
    fn detailed(path: &ModelPath<'_>, expected: &'static str, detail: Detail) -> Self {
        match Memory::new(&mut Resident).boxed(detail) {
            Ok(detail) => {
                let mut error = Self::mismatch(path, expected);
                if let Ok(location) = &mut error.path {
                    location.detail = Some(detail);
                }
                error
            }
            Err(cause) => Self::storage(path, cause),
        }
    }

    /// A malformed value at `path`, keeping the codec or conversion cause.
    /// If physical storage for the cause is refused, retain that refusal.
    pub fn malformed(
        path: &ModelPath<'_>,
        expected: &'static str,
        cause: impl NativeError + 'static,
    ) -> Self {
        let mut admission = Resident;
        let mut memory = Memory::new(&mut admission);
        let cause = match memory.boxed(cause) {
            Ok(cause) => cause,
            Err(cause) => return Self::storage(path, cause),
        };
        Self {
            path: path.capture(),
            kind: ModelErrorKind::Malformed { expected, cause },
        }
    }

    /// A sink failure at `path`.
    #[must_use]
    pub fn sink(path: &ModelPath<'_>, error: std::io::Error) -> Self {
        Self {
            path: path.capture(),
            kind: ModelErrorKind::Sink(error),
        }
    }

    /// Name the input byte ceiling and the length that exceeded it.
    #[must_use]
    pub fn input_limit(path: &ModelPath<'_>, actual: usize, maximum: usize) -> Self {
        Self {
            path: path.capture(),
            kind: ModelErrorKind::InputLimit { actual, maximum },
        }
    }

    fn trailing_input(path: &ModelPath<'_>) -> Self {
        Self {
            path: path.capture(),
            kind: ModelErrorKind::TrailingInput,
        }
    }

    /// An original physical model storage refusal at this path.
    #[must_use]
    pub fn storage(path: &ModelPath<'_>, cause: StorageError) -> Self {
        Self {
            path: path.capture(),
            kind: ModelErrorKind::Storage(cause),
        }
    }

    /// The path where the failure occurred, in root-to-leaf order.
    ///
    /// # Errors
    /// Return the original diagnostic storage refusal if the path could not
    /// be retained. The model failure and its cause remain available.
    pub fn path(&self) -> Result<&[PathSegment], StorageError> {
        self.path
            .as_ref()
            .map(|location| location.segments.as_slice())
            .map_err(|cause| *cause)
    }

    /// The reason for the failure.
    #[must_use]
    pub const fn kind(&self) -> &ModelErrorKind {
        &self.kind
    }
}

impl fmt::Display for ModelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("at ")?;
        format_path(self.path(), f)?;
        f.write_str(": ")?;
        match &self.kind {
            ModelErrorKind::Mismatch { expected } => {
                write!(f, "value is not a {expected}")
            }
            ModelErrorKind::Sink(_) => f.write_str("output refused"),
            ModelErrorKind::Malformed { expected, .. } => {
                write!(f, "value is not a readable {expected}")
            }
            ModelErrorKind::InputLimit { actual, maximum } => {
                write!(
                    f,
                    "input is {actual} bytes, above the {maximum}-byte ceiling"
                )
            }
            ModelErrorKind::TrailingInput => f.write_str("content follows the model"),
            ModelErrorKind::Storage(_) => f.write_str("model storage refused"),
        }
    }
}

impl std::error::Error for ModelError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match &self.kind {
            ModelErrorKind::Sink(error) => Some(error),
            ModelErrorKind::Malformed { cause, .. } => Some(cause.as_ref()),
            ModelErrorKind::Storage(cause) => Some(cause),
            ModelErrorKind::Mismatch { .. }
            | ModelErrorKind::InputLimit { .. }
            | ModelErrorKind::TrailingInput => None,
        }
    }
}

impl StructuredError for ModelErrorKind {
    fn visit<'error>(&'error self, visitor: &mut dyn ErrorVisitor<'error>) {
        match self {
            Self::Mismatch { expected } => {
                visitor.variant("model.mismatch");
                visitor.value(Some("expected"), ErrorValue::Code(expected));
            }
            Self::Sink(error) => {
                visitor.variant("model.sink");
                visitor.value(Some("cause"), ErrorValue::Cause(error));
            }
            Self::Malformed { expected, cause } => {
                visitor.variant("model.malformed");
                visitor.value(Some("expected"), ErrorValue::Code(expected));
                visitor.value(Some("cause"), ErrorValue::Cause(cause.as_ref()));
            }
            Self::InputLimit { actual, maximum } => {
                visitor.variant("model.input-limit");
                visitor.value(Some("actual"), ErrorValue::ByteCount(*actual as u128));
                visitor.value(Some("maximum"), ErrorValue::ByteCount(*maximum as u128));
            }
            Self::TrailingInput => visitor.variant("model.trailing-input"),
            Self::Storage(cause) => {
                visitor.variant("model.storage");
                visitor.value(Some("cause"), ErrorValue::Cause(cause));
            }
        }
    }
}

impl StructuredError for ModelError {
    fn visit<'error>(&'error self, visitor: &mut dyn ErrorVisitor<'error>) {
        self.kind.visit(visitor);
        let segments = match &self.path {
            Ok(location) => {
                if let Some(detail) = &location.detail {
                    visitor.value(Some("detail"), ErrorValue::Record(&**detail));
                }
                &location.segments
            }
            Err(cause) => {
                visitor.value(Some("path"), ErrorValue::Cause(cause));
                return;
            }
        };
        visitor.begin_list(Some("path"), segments.len());
        for segment in segments {
            match segment {
                PathSegment::Field(name) => {
                    visitor.begin_record(None, "model.path.field");
                    visitor.value(Some("name"), ErrorValue::Text(name));
                }
                PathSegment::Index(index) => {
                    visitor.begin_record(None, "model.path.index");
                    visitor.value(Some("index"), ErrorValue::Unsigned(*index as u128));
                }
                PathSegment::Key(key) => {
                    visitor.begin_record(None, "model.path.key");
                    visitor.value(Some("key"), ErrorValue::Text(key));
                }
            }
            visitor.end_record();
        }
        visitor.end_list();
    }
}

#[derive(Debug)]
struct SinkCount {
    offered: usize,
    accepted: usize,
}

impl fmt::Display for SinkCount {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(if self.accepted == 0 {
            "sink accepted no bytes"
        } else {
            "sink reported more bytes than it was offered"
        })
    }
}
impl std::error::Error for SinkCount {}
impl StructuredError for SinkCount {
    purrdf_hash::error_visit! {
        @record self { offered, accepted } => "model-sink-count" {
            "offered" => ByteCount(self.offered as u128), "accepted" => ByteCount(self.accepted as u128)
        }
    }
}

/// A caller-owned destination for encoded bytes.
///
/// A sink may accept fewer bytes than offered. [`Sink::write_all_bytes`] loops
/// until the whole slice is accepted or the sink fails.
pub trait Sink {
    /// Accept a prefix of `bytes`, returning how many were taken.
    ///
    /// # Errors
    /// The sink's own failure, unchanged.
    fn write_some(&mut self, bytes: &[u8]) -> std::io::Result<usize>;

    /// Accept every byte of `bytes`, retrying short writes and interruptions.
    ///
    /// # Errors
    /// The first failure from [`write_some`](Self::write_some) other than
    /// [`std::io::ErrorKind::Interrupted`]; [`std::io::ErrorKind::WriteZero`]
    /// when a sink accepts nothing; and [`std::io::ErrorKind::InvalidData`] when
    /// a sink reports more bytes than it was offered.
    /// The sink retains the prefix accepted before a failure.
    fn write_all_bytes(&mut self, mut bytes: &[u8]) -> std::io::Result<()> {
        while !bytes.is_empty() {
            let count = accepted(bytes.len(), self.write_some(bytes))?;
            bytes = &bytes[count..];
        }
        Ok(())
    }
}

#[cold]
fn invalid_count(offered: usize, accepted: usize) -> std::io::Error {
    let kind = if accepted == 0 {
        std::io::ErrorKind::WriteZero
    } else {
        std::io::ErrorKind::InvalidData
    };
    error::io_error(kind, SinkCount { offered, accepted })
}

#[inline]
fn accepted(offered: usize, result: std::io::Result<usize>) -> std::io::Result<usize> {
    match result {
        Ok(count) if (1..=offered).contains(&count) => Ok(count),
        Ok(accepted) => Err(invalid_count(offered, accepted)),
        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => Ok(0),
        Err(error) => Err(error),
    }
}

impl<W: std::io::Write + ?Sized> Sink for W {
    fn write_some(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.write(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sink_that_takes_nothing_is_a_write_zero_failure() {
        struct Closed;
        impl Sink for Closed {
            fn write_some(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Ok(0)
            }
        }
        let error = Closed.write_all_bytes(b"x").unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::WriteZero);
    }

    #[test]
    fn a_sink_that_reports_more_than_offered_is_invalid_data_not_a_panic() {
        struct Greedy;
        impl Sink for Greedy {
            fn write_some(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                Ok(bytes.len() + 1)
            }
        }
        let error = Greedy.write_all_bytes(b"x").unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn an_interrupted_write_is_retried_and_other_failures_are_not() {
        struct Interrupting(bool);
        impl Sink for Interrupting {
            fn write_some(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                if self.0 {
                    self.0 = false;
                    return Err(std::io::Error::from(std::io::ErrorKind::Interrupted));
                }
                Ok(bytes.len())
            }
        }
        let mut sink = Interrupting(true);
        sink.write_all_bytes(b"ok").unwrap();

        struct Broken;
        impl Sink for Broken {
            fn write_some(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("broken"))
            }
        }
        assert!(Broken.write_all_bytes(b"x").is_err());
    }

    #[test]
    fn a_map_key_segment_renders_in_the_path_and_the_neighbour_field_does_not() {
        let root = ModelPath::root();
        let labels = root.field("labels");
        let error = ModelError::mismatch(&labels.key("en-GB"), "label");
        assert_eq!(
            error.to_string(),
            "at .labels[\"en-GB\"]: value is not a label"
        );
        let error = ModelError::mismatch(&labels, "map");
        assert_eq!(error.to_string(), "at .labels: value is not a map");
    }
}
