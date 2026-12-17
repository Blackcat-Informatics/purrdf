// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Bounded emission: one document written to a caller's sink, one definition
//! at a time, without holding the document's definitions.

use super::{
    Definitions, Map, Namespaces, SchemaCompilationKey, SchemaCompileError, SchemaCompileRequest,
    SchemaRelationSurface, SchemaSurfaceMode, Value, ValueVocabProjection, emit_shaped,
    emit_surface, openapi_doc, rewrite_openapi_references, root_schema, surface_projection,
    to_pretty,
};
use purrdf_core::LossLedger;
use std::collections::BTreeSet;
use std::io::Write;

/// The document a streamed emission writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchemaDocument {
    /// The JSON Schema (draft 2020-12) of [`CompiledSchema::schema_json`](super::CompiledSchema::schema_json).
    JsonSchema,
    /// The OpenAPI 3.1 document of [`CompiledSchema::openapi_json`](super::CompiledSchema::openapi_json).
    OpenApi,
}

impl SchemaDocument {
    /// The text that opens the definitions object of the document, how deep
    /// that object's members sit, and the text before and after it in an
    /// otherwise complete rendering.
    fn layout(self, ns: &Namespaces) -> Result<Layout, SchemaCompileError> {
        let (text, marker, depth) = match self {
            Self::JsonSchema => (to_pretty(&root_schema(ns)), "\"$defs\": {}", 2),
            Self::OpenApi => (to_pretty(&openapi_doc(Map::new())?), "\"schemas\": {}", 3),
        };
        let Some((before, after)) = text.split_once(marker) else {
            return Err(SchemaCompileError::EnvelopeLayout {
                document: match self {
                    Self::JsonSchema => "JSON Schema",
                    Self::OpenApi => "OpenAPI",
                },
            });
        };
        Ok(Layout {
            head: format!("{before}{}", &marker[..marker.len() - 1]),
            tail: format!("}}{after}"),
            depth,
        })
    }
}

struct Layout {
    /// The document up to and including the `{` of the definitions object.
    head: String,
    /// The document after the `{}` of the definitions object.
    tail: String,
    /// The nesting depth of the definitions object's members.
    depth: usize,
}

/// A document in progress: definitions are written as they are defined.
struct StreamDefinitions<'w, W: Write> {
    out: &'w mut W,
    document: SchemaDocument,
    layout: Layout,
    keys: BTreeSet<String>,
    scratch: String,
    bytes: u64,
}

impl<W: Write> StreamDefinitions<'_, W> {
    fn write(&mut self) -> Result<(), SchemaCompileError> {
        self.out
            .write_all(self.scratch.as_bytes())
            .map_err(|cause| SchemaCompileError::Sink(cause.into()))?;
        self.bytes = self.bytes.saturating_add(self.scratch.len() as u64);
        Ok(())
    }

    fn start(&mut self) -> Result<(), SchemaCompileError> {
        self.scratch.clear();
        self.scratch.push_str(&self.layout.head);
        self.write()
    }

    fn finish(&mut self) -> Result<(), SchemaCompileError> {
        self.scratch.clear();
        self.scratch.push('\n');
        push_indent(&mut self.scratch, self.layout.depth - 1);
        self.scratch.push_str(&self.layout.tail);
        self.write()
    }
}

fn push_indent(out: &mut String, depth: usize) {
    out.extend(std::iter::repeat_n(' ', 2 * depth));
}

impl<W: Write> Definitions for StreamDefinitions<'_, W> {
    fn contains(&self, key: &str) -> bool {
        self.keys.contains(key)
    }

    fn define(&mut self, key: String, mut body: Value) -> Result<(), SchemaCompileError> {
        if self.keys.contains(&key) {
            return Err(SchemaCompileError::DefinitionCollision {
                first: "an earlier definition".to_owned(),
                second: "a later definition".to_owned(),
                key,
            });
        }
        if self.document == SchemaDocument::OpenApi {
            let mut resident = purrdf_lex::allocation::Resident;
            let mut memory = purrdf_lex::allocation::Memory::new(&mut resident);
            rewrite_openapi_references(std::iter::once(&mut body), &mut memory).map_err(
                |error| {
                    SchemaCompileError::Materialization(
                        crate::PreparationRefusal::Storage(error).into(),
                    )
                },
            )?;
        }
        let text = crate::json_model::write_pretty(&body);
        drop(body);
        self.scratch.clear();
        self.scratch
            .push_str(if self.keys.is_empty() { "\n" } else { ",\n" });
        push_indent(&mut self.scratch, self.layout.depth);
        crate::json_model::push_json_string(&mut self.scratch, &key);
        self.scratch.push_str(": ");
        // A string holds no raw line break, so each break in the text is a
        // structural one and takes the indentation of the member.
        for (index, line) in text.split('\n').enumerate() {
            if index > 0 {
                self.scratch.push('\n');
                push_indent(&mut self.scratch, self.layout.depth);
            }
            self.scratch.push_str(line);
        }
        self.keys.insert(key);
        self.write()
    }
}

/// The result of a streamed emission: the losses and the identity of the
/// inputs, with the document already in the sink.
#[derive(Debug, Clone)]
pub struct SchemaStreamCompilation {
    /// Every dropped, un-mappable construct, as [`CompiledSchema::losses`](super::CompiledSchema::losses).
    pub losses: LossLedger,
    /// Exact identity of every compilation input and policy constant.
    pub key: SchemaCompilationKey,
    /// The bytes written to the sink.
    pub bytes: u64,
}

impl SchemaRelationSurface<'_, '_> {
    /// Write one document to `sink`, one definition at a time. The document is
    /// the one [`Self::compile`] materializes, with its definitions in the
    /// order they are produced rather than in key order: the definitions of
    /// the shapes' classes in shape order, then the classes only the ontology
    /// names in key order, then `Annotation`, `Node`, the value-vocabulary
    /// enumerations, the restriction fragments, the shared literal definition
    /// and the shared field and catalog definitions. JSON objects are
    /// unordered, so the document is the same schema, with the same class
    /// shapes, field cardinalities, references and losses; each shared field
    /// definition is written once and referenced by every class that uses it.
    /// A class definition is dropped as soon as it is written. The emission
    /// holds, until the document ends, the keys of the definitions written, the
    /// losses, the shared field and catalog definition bodies (each written once,
    /// at the end, because the classes that use them are still being emitted), the
    /// value-vocabulary enumerations, and the `Node` definition, whose size grows
    /// with the number of classes.
    ///
    /// The request's
    /// [`coverage_memory_limit`](SchemaCompileRequest::coverage_memory_limit)
    /// bounds the relation, enforced when it is assembled; the schema is not
    /// held, so no estimate of it is added.
    ///
    /// # Errors
    ///
    /// [`SchemaCompileError::Sink`] when the sink refuses a write,
    /// [`SchemaCompileError::DefinitionCollision`] when two definitions share a
    /// key, and the errors of [`compile_schema`](super::compile_schema)
    /// otherwise. After an error the sink holds an incomplete document, which
    /// the caller discards.
    pub fn stream<W: Write>(
        &self,
        document: SchemaDocument,
        sink: &mut W,
    ) -> Result<SchemaStreamCompilation, SchemaCompileError> {
        let request = self.request;
        let ns = request.namespaces();
        let mut defs = StreamDefinitions {
            out: sink,
            document,
            layout: document.layout(ns)?,
            keys: BTreeSet::new(),
            scratch: String::new(),
            bytes: 0,
        };
        defs.start()?;
        let projection: Option<ValueVocabProjection<'_>> = surface_projection(request);
        let losses = match request.mode() {
            SchemaSurfaceMode::ShapedOnly => {
                emit_shaped(request.shapes(), ns, projection.as_ref(), &mut defs)?
            }
            SchemaSurfaceMode::OntologyComplete => emit_surface(
                request.shapes(),
                ns,
                projection.as_ref(),
                &self.surface,
                &mut defs,
            )?,
        };
        defs.finish()?;
        Ok(SchemaStreamCompilation {
            losses,
            key: self.key.clone(),
            bytes: defs.bytes,
        })
    }
}

/// Assemble the relation of `request` and write one document of it to `sink`:
/// [`SchemaCompileRequest::assemble_relation`] then
/// [`SchemaRelationSurface::stream`]. A consumer that needs both documents
/// assembles once and streams twice.
///
/// # Errors
///
/// As [`SchemaCompileRequest::assemble_relation`] and
/// [`SchemaRelationSurface::stream`].
pub fn stream_schema_relation<W: Write>(
    request: &SchemaCompileRequest<'_>,
    control: &mut purrdf_core::CanonicalizationControl<'_>,
    document: SchemaDocument,
    sink: &mut W,
) -> Result<SchemaStreamCompilation, SchemaCompileError> {
    request.assemble_relation(control)?.stream(document, sink)
}
