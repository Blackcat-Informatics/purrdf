// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! `purrdf-model` — a standalone typed model and codec contract.
//!
//! An application implements [`Encode`] and [`Decode`] for its own types and
//! for its own formats without importing the umbrella crate or the query
//! engine. Values are read from borrowed input and written into caller-owned
//! sinks. Every failure is a [`ModelError`] that names the model path where it
//! occurred and keeps the original cause.
//!
//! # Contract
//!
//! - [`Decode::decode`] borrows from its input for `'de`. An implementation
//!   that does not need to own its data returns values that point into the
//!   input and allocates nothing for them.
//! - [`Encode::encode`] writes through a [`Sink`]. A sink may accept fewer
//!   bytes than offered; the encoder must continue with the remainder. A sink
//!   that fails returns that failure, and the path of the value being written
//!   is reported with it.
//! - A [`ModelError`] carries its [`ModelPath`]. Nothing in this crate renders
//!   an error to text except its `Display` implementation.

use std::fmt;

use purrdf_hash::error::{ErrorValue, ErrorVisitor, StructuredError};

/// The position of a value inside a model: the names and indices from the root.
///
/// A path is built by the codec as it descends. Each segment is a field name, a
/// sequence index or a map key rendered as text.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ModelPath {
    segments: Vec<PathSegment>,
}

/// One step of a [`ModelPath`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathSegment {
    /// A named field of a record.
    Field(&'static str),
    /// A position inside a sequence.
    Index(usize),
    /// A map key, as its source text.
    Key(String),
}

impl ModelPath {
    /// The root path, naming the value the caller started from.
    #[must_use]
    pub const fn root() -> Self {
        Self {
            segments: Vec::new(),
        }
    }

    /// The segments from the root, outermost first.
    #[must_use]
    pub fn segments(&self) -> &[PathSegment] {
        &self.segments
    }

    /// This path extended by one field.
    #[must_use]
    pub fn field(&self, name: &'static str) -> Self {
        self.with(PathSegment::Field(name))
    }

    /// This path extended by one sequence index.
    #[must_use]
    pub fn index(&self, index: usize) -> Self {
        self.with(PathSegment::Index(index))
    }

    fn with(&self, segment: PathSegment) -> Self {
        let mut segments = Vec::with_capacity(self.segments.len() + 1);
        segments.extend_from_slice(&self.segments);
        segments.push(segment);
        Self { segments }
    }
}

impl fmt::Display for ModelPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.segments.is_empty() {
            return f.write_str("<root>");
        }
        for segment in &self.segments {
            match segment {
                PathSegment::Field(name) => write!(f, ".{name}")?,
                PathSegment::Index(index) => write!(f, "[{index}]")?,
                PathSegment::Key(key) => write!(f, "[{key:?}]")?,
            }
        }
        Ok(())
    }
}

/// Why a value could not be encoded or decoded, with the path where it failed.
#[derive(Debug)]
pub struct ModelError {
    path: ModelPath,
    /// The path rendered once, so structured inspection can borrow it.
    rendered: String,
    kind: ModelErrorKind,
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
}

impl ModelError {
    /// A mismatch at `path` against the expected model type.
    #[must_use]
    pub fn mismatch(path: ModelPath, expected: &'static str) -> Self {
        Self {
            rendered: path.to_string(),
            path,
            kind: ModelErrorKind::Mismatch { expected },
        }
    }

    /// A sink failure at `path`.
    #[must_use]
    pub fn sink(path: ModelPath, error: std::io::Error) -> Self {
        Self {
            rendered: path.to_string(),
            path,
            kind: ModelErrorKind::Sink(error),
        }
    }

    /// The model path where the failure occurred.
    #[must_use]
    pub const fn path(&self) -> &ModelPath {
        &self.path
    }

    /// The reason for the failure.
    #[must_use]
    pub const fn kind(&self) -> &ModelErrorKind {
        &self.kind
    }
}

impl fmt::Display for ModelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.kind {
            ModelErrorKind::Mismatch { expected } => {
                write!(f, "value at {} is not a {expected}", self.path)
            }
            ModelErrorKind::Sink(_) => write!(f, "output refused at {}", self.path),
        }
    }
}

impl std::error::Error for ModelError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match &self.kind {
            ModelErrorKind::Sink(error) => Some(error),
            ModelErrorKind::Mismatch { .. } => None,
        }
    }
}

impl StructuredError for ModelError {
    fn visit<'error>(&'error self, visitor: &mut dyn ErrorVisitor<'error>) {
        match &self.kind {
            ModelErrorKind::Mismatch { expected } => {
                visitor.variant("model.mismatch");
                visitor.value(Some("expected"), ErrorValue::Code(expected));
            }
            ModelErrorKind::Sink(_) => visitor.variant("model.sink"),
        }
        visitor.value(Some("path"), ErrorValue::Text(&self.rendered));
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

    /// Accept every byte of `bytes`, retrying short writes.
    ///
    /// # Errors
    /// The first failure from [`write_some`](Self::write_some), or
    /// [`std::io::ErrorKind::WriteZero`] when a sink accepts nothing.
    fn write_all_bytes(&mut self, mut bytes: &[u8]) -> std::io::Result<()> {
        while !bytes.is_empty() {
            match self.write_some(bytes)? {
                0 => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::WriteZero,
                        "sink accepted no bytes",
                    ));
                }
                taken => bytes = &bytes[taken..],
            }
        }
        Ok(())
    }
}

impl Sink for Vec<u8> {
    fn write_some(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.extend_from_slice(bytes);
        Ok(bytes.len())
    }
}

/// A value that can be written to a [`Sink`].
pub trait Encode {
    /// Write this value into `sink`.
    ///
    /// # Errors
    /// [`ModelError`] carrying the path of the value whose write failed.
    fn encode<S: Sink>(&self, path: &ModelPath, sink: &mut S) -> Result<(), ModelError>;
}

/// A value that can be read from borrowed input.
pub trait Decode<'de>: Sized {
    /// Read a value of this type from `input`.
    ///
    /// # Errors
    /// [`ModelError`] carrying the path of the value that did not match.
    fn decode(path: &ModelPath, input: &'de [u8]) -> Result<Self, ModelError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A sink that accepts at most two bytes per call, to exercise short writes.
    struct Trickle(Vec<u8>);

    impl Sink for Trickle {
        fn write_some(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            let take = bytes.len().min(2);
            self.0.extend_from_slice(&bytes[..take]);
            Ok(take)
        }
    }

    #[test]
    fn short_writes_are_retried_until_the_slice_is_taken() {
        let mut sink = Trickle(Vec::new());
        sink.write_all_bytes(b"typed model").unwrap();
        assert_eq!(sink.0, b"typed model");
    }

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
    fn an_error_names_its_path_and_keeps_the_sink_cause() {
        let path = ModelPath::root().field("server").index(2);
        let error = ModelError::sink(path, std::io::Error::other("disk full"));
        assert_eq!(error.to_string(), "output refused at .server[2]");
        assert!(std::error::Error::source(&error).is_some());
    }
}
