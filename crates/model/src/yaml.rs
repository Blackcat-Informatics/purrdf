// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Typed documents in the native YAML 1.2 Core profile.
//!
//! Read one document with [Yaml::decode] or get all document values in input
//! order with [Yaml::decode_stream]. A stream with no documents is distinct
//! from an explicit empty document, which supplies Core null. Acyclic aliases
//! refer to their original values and count toward the expanded stream bounds.
//! Core tags must match their nodes. Other tags and non-finite numbers are
//! refused. Map keys can be typed scalars, and records require text field
//! names. Repeated resolved keys are errors. No merge-key extension is applied.
//! Core has no temporal scalar type. Date-like text remains text, and typed
//! temporal values and keys are refused on read and write.
//!
//! Encoding writes each completed model document in flow layout with an
//! explicit start marker. It preserves model member order and uses Lex scalar
//! quoting. Floating keys share one Core domain and widen single precision
//! exactly before formatting. Options use null for absence and a transparent present value.
//! A present option whose value encodes as null is refused, as are collection
//! keys and byte strings. Enums use the external representation of
//! [`ExternalEnumWriter`]: a unit variant is its name as a string, and any
//! other variant is a one-entry mapping from the variant name to the payload.
//! Internal, adjacent and untagged enum representations are refused.
//! A read returns no partial document vector. A write retains the confirmed
//! sink prefix and reports its progress on failure.

use std::{error::Error as _, fmt, num::NonZeroUsize};

use purrdf_lex::{
    allocation::{Memory, Resident},
    yaml as lex,
};

use crate::{
    Decode, Encode, ExternalEnumReader, ExternalEnumWriter, ModelError, ModelPath, ReadHint, Sink,
    ValueReader, ValueWriter,
};

mod key;
mod reader;
mod writer;

/// Aggregate limits for lexical admission and Core traversal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReadLimits {
    /// Whole-stream lexical, document, occurrence and allocation bounds.
    pub syntax: lex::SyntaxStreamLimits,
    /// Expanded semantic, numeric and allocation bounds, including the retained syntax.
    pub core: lex::SyntaxProjectionLimits,
}

impl Default for ReadLimits {
    fn default() -> Self {
        Self {
            syntax: lex::SyntaxStreamLimits {
                syntax: lex::SyntaxLimits::DEFAULT,
                max_documents: 1024,
            },
            core: lex::SyntaxProjectionLimits::DEFAULT,
        }
    }
}

/// Bounds for the serial writer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WriteLimits {
    /// Maximum documents in this write.
    pub max_documents: usize,
    /// Maximum wire nesting of maps and sequences.
    pub max_depth: usize,
    /// Maximum encoded bytes per document, including its marker and line ending.
    pub max_document_bytes: usize,
    /// Maximum live working bytes per document, including transparent frames,
    /// key indexes, scalar spelling and the buffered document.
    pub max_allocation_bytes: usize,
}

impl Default for WriteLimits {
    fn default() -> Self {
        Self {
            max_documents: 1024,
            max_depth: lex::Limits::DEFAULT.max_depth,
            max_document_bytes: lex::SyntaxLimits::DEFAULT.max_input_bytes,
            max_allocation_bytes: lex::SyntaxProjectionLimits::DEFAULT.max_allocation_bytes,
        }
    }
}

/// Progress through one encoding operation.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct WriteProgress {
    /// Complete documents confirmed by the sink.
    pub documents: usize,
    /// Bytes confirmed by the sink, including any prefix of a failed document.
    pub bytes: usize,
}

/// Why a typed YAML operation failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum ErrorKind {
    /// The original native syntax or admission refusal.
    Syntax(lex::Error),
    /// Failure at a typed model position, retaining any original cause.
    Model(ModelError),
    /// A single-document call received a stream without a document.
    MissingDocument,
    /// A single-document call received at least two documents.
    MultipleDocuments,
    /// Encoding would exceed the configured document count.
    OutputDocuments {
        /// Maximum document count.
        limit: usize,
    },
}

impl purrdf_hash::error::StructuredError for ErrorKind {
    purrdf_hash::error_visit! {
        Syntax(error) => "model-yaml-syntax" { "cause" => Cause(error) },
        Model(error) => "model-yaml-value" { "cause" => Cause(error) },
        MissingDocument => "model-yaml-missing-document" {},
        MultipleDocuments => "model-yaml-multiple-documents" {},
        OutputDocuments { limit } => "model-yaml-output-documents" { "limit" => Unsigned(*limit as u128) },
    }
}

struct SourcePosition {
    offset: usize,
    line: NonZeroUsize,
    column: usize,
}

enum Context {
    Read {
        document: Option<NonZeroUsize>,
        position: Option<SourcePosition>,
    },
    Write {
        document: usize,
        progress: WriteProgress,
    },
}

/// A failure retaining document, source and model locations where applicable.
#[derive(Debug)]
pub struct Error {
    context: Context,
    kind: ErrorKind,
}

purrdf_hash::debug_non_exhaustive!(Context {});

impl Error {
    /// The one-based document ordinal when the failure concerns a document.
    pub const fn document(&self) -> Option<usize> {
        match self.context {
            Context::Read {
                document: Some(document),
                ..
            } => Some(document.get()),
            Context::Read { document: None, .. } => None,
            Context::Write { document, .. } => Some(document),
        }
    }

    /// Original absolute source position for a positioned read failure.
    pub const fn position(&self) -> Option<lex::Position> {
        match self.context {
            Context::Read {
                position: Some(ref position),
                ..
            } => Some(lex::Position {
                offset: position.offset,
                line: position.line.get(),
                column: position.column,
            }),
            _ => None,
        }
    }

    /// Confirmed prefix of this write, or zero progress on read.
    pub const fn progress(&self) -> WriteProgress {
        match self.context {
            Context::Write { progress, .. } => progress,
            Context::Read { .. } => WriteProgress {
                documents: 0,
                bytes: 0,
            },
        }
    }

    /// The typed failure, including the original model path when available.
    pub const fn kind(&self) -> &ErrorKind {
        &self.kind
    }

    fn read(source: &str, document: Option<usize>, at: usize, kind: ErrorKind) -> Self {
        Self {
            context: Context::Read {
                document: document.and_then(NonZeroUsize::new),
                position: lex::Position::at(source, at).map(|position| SourcePosition {
                    offset: position.offset,
                    line: NonZeroUsize::new(position.line).expect("Lex source lines are one-based"),
                    column: position.column,
                }),
            },
            kind,
        }
    }

    fn syntax(source: &str, document: Option<usize>, error: lex::Error) -> Self {
        Self::read(source, document, error.offset(), ErrorKind::Syntax(error))
    }

    fn write(document: usize, progress: WriteProgress, kind: ErrorKind) -> Self {
        Self {
            context: Context::Write { document, progress },
            kind,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(document) = self.document() {
            write!(f, "YAML document {document}")?;
            if let Some(position) = self.position() {
                write!(f, " at line {} column {}", position.line, position.column)?;
            }
            f.write_str(": ")?;
        }
        match &self.kind {
            ErrorKind::Syntax(error) => error.fmt(f),
            ErrorKind::Model(error) => error.fmt(f),
            ErrorKind::MissingDocument => f.write_str("expected one document, found none"),
            ErrorKind::MultipleDocuments => f.write_str("expected one document, found another"),
            ErrorKind::OutputDocuments { limit } => write!(f, "output exceeds {limit} documents"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match &self.kind {
            ErrorKind::Syntax(error) => Some(error),
            ErrorKind::Model(error) => Some(error),
            _ => None,
        }
    }
}

impl purrdf_hash::error::StructuredError for Error {
    fn visit<'error>(&'error self, visitor: &mut dyn purrdf_hash::error::ErrorVisitor<'error>) {
        use purrdf_hash::error::ErrorValue;
        visitor.variant("model-yaml");
        if let Some(document) = self.document() {
            visitor.value(Some("document"), ErrorValue::Unsigned(document as u128));
        }
        if let Some(position) = self.position() {
            visitor.value(
                Some("offset"),
                ErrorValue::ByteCount(position.offset as u128),
            );
            visitor.value(Some("line"), ErrorValue::Unsigned(position.line as u128));
            visitor.value(
                Some("column"),
                ErrorValue::Unsigned(position.column as u128),
            );
        }
        visitor.value(
            Some("documents-written"),
            ErrorValue::Unsigned(self.progress().documents as u128),
        );
        visitor.value(
            Some("bytes-written"),
            ErrorValue::ByteCount(self.progress().bytes as u128),
        );
        visitor.value(Some("cause"), ErrorValue::Cause(&self.kind));
    }
}

/// A model adapter for single documents and complete streams.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Yaml {
    /// Read admission policy.
    pub read: ReadLimits,
    /// Write admission policy.
    pub write: WriteLimits,
}

impl Yaml {
    fn syntax<'input>(&self, source: &'input str) -> Result<lex::SyntaxStream<'input>, Error> {
        lex::read_syntax_stream_located(source, self.read.syntax, lex::SyntaxKeyPolicy::Deferred)
            .map_err(|(document, error)| Error::syntax(source, document, error))
    }

    fn core<'arena, 'input>(
        &self,
        syntax: &'arena lex::SyntaxStream<'input>,
    ) -> Result<lex::CoreScalars<'arena, 'input>, Error> {
        syntax
            .core_scalars(self.read.core)
            .map_err(|(document, error)| Error::syntax(syntax.source(), document, error))
    }

    /// Decode exactly one document, including an explicitly empty document
    /// if the model accepts null.
    ///
    /// # Errors
    /// Refuses absent or additional documents, native input errors, and typed
    /// construction failures. The error names the document and model path.
    pub fn decode<'input, T: Decode<'input>>(&self, source: &'input str) -> Result<T, Error> {
        let syntax = self.syntax(source)?;
        let root = match syntax.documents() {
            [] => {
                return Err(Error::read(
                    source,
                    Some(1),
                    source.len(),
                    ErrorKind::MissingDocument,
                ));
            }
            [one] => one.root,
            [_, second, ..] => {
                let at = second
                    .start_marker
                    .map_or(second.span.start, |span| span.start);
                return Err(Error::read(
                    source,
                    Some(2),
                    at,
                    ErrorKind::MultipleDocuments,
                ));
            }
        };
        let mut core = self.core(&syntax)?;
        decode_document(&syntax, &mut core, root, 1)
    }

    /// Decode every document under shared stream budgets, in source order.
    /// A stream without documents produces an empty vector.
    ///
    /// # Errors
    /// Returns the first native or model failure. No partial vector is returned.
    pub fn decode_stream<'input, T: Decode<'input>>(
        &self,
        source: &'input str,
    ) -> Result<Vec<T>, Error> {
        let syntax = self.syntax(source)?;
        let mut core = self.core(&syntax)?;
        let mut values = Vec::new();
        let path = ModelPath::root();
        let mut resident = Resident;
        let mut memory = Memory::new(&mut resident);
        memory
            .reserve(&mut values, syntax.documents().len())
            .map_err(|cause| {
                Error::read(
                    source,
                    None,
                    0,
                    ErrorKind::Model(ModelError::storage(&path, cause)),
                )
            })?;
        for (index, doc) in syntax.documents().iter().enumerate() {
            values.push(decode_document(&syntax, &mut core, doc.root, index + 1)?);
        }
        Ok(values)
    }

    /// Encode one complete document with an explicit start marker.
    ///
    /// # Errors
    /// Returns the document and model failure and the confirmed output prefix.
    pub fn encode(
        &self,
        value: &(impl Encode + ?Sized),
        sink: &mut (impl Sink + ?Sized),
    ) -> Result<WriteProgress, Error> {
        self.encode_stream(core::iter::once(value), sink)
    }

    /// Encode documents in iterator order. Each completed model document is
    /// offered to the sink before the next is encoded. An empty iterator writes
    /// no bytes.
    ///
    /// # Errors
    /// A failed model document sends no bytes from that document. A sink
    /// failure can retain a document prefix. Progress counts only accepted bytes.
    pub fn encode_stream<'value, T: Encode + ?Sized + 'value>(
        &self,
        values: impl IntoIterator<Item = &'value T>,
        sink: &mut (impl Sink + ?Sized),
    ) -> Result<WriteProgress, Error> {
        let path = ModelPath::root();
        let mut sink = writer::Counted::new(sink);
        for value in values {
            let document = sink.progress.documents.saturating_add(1);
            if sink.progress.documents >= self.write.max_documents {
                return Err(Error::write(
                    document,
                    sink.progress,
                    ErrorKind::OutputDocuments {
                        limit: self.write.max_documents,
                    },
                ));
            }
            let mut writer = ExternalEnumWriter::new(writer::Writer::new(self.write));
            value
                .encode(&path, &mut writer)
                .and_then(|()| writer.finish(&path))
                .map_err(|error| Error::write(document, sink.progress, ErrorKind::Model(error)))?;
            sink.write_all_bytes(writer.get_ref().output.as_bytes())
                .map_err(|error| {
                    Error::write(
                        document,
                        sink.progress,
                        ErrorKind::Model(ModelError::sink(&path, error)),
                    )
                })?;
            sink.progress.documents = document;
        }
        Ok(sink.progress)
    }
}

fn decode_document<'arena, 'input, T: Decode<'input>>(
    syntax: &'arena lex::SyntaxStream<'input>,
    core: &mut lex::CoreScalars<'arena, 'input>,
    root: lex::NodeId,
    document: usize,
) -> Result<T, Error> {
    let path = ModelPath::root();
    let mut reader = ExternalEnumReader::new(reader::Reader::new(syntax, core, root));
    let value = T::decode(&path, &mut reader).and_then(|value| {
        if reader.read(&path, ReadHint::Any)?.is_some() {
            return Err(ModelError::trailing_input(&path));
        }
        reader.get_mut().release(&path)?;
        Ok(value)
    });
    let reached = reader.get_ref().at;
    value.map_err(|error| {
        // Native refusals can point at a property's tag rather than its node.
        let at = error
            .source()
            .and_then(|source| source.downcast_ref::<lex::Error>())
            .map_or(reached, lex::Error::offset);
        Error::read(syntax.source(), Some(document), at, ErrorKind::Model(error))
    })
}
