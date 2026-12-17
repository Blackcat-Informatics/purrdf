// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Bounded emission: one document written to a caller's sink, one definition
//! at a time, without holding the document's definitions.

use super::{
    CoverageForm, Definitions, Map, Namespaces, SchemaCompilationKey, SchemaCompileError,
    SchemaCompileRequest, SchemaSurfaceMode, Value, ValueVocabProjection, emit_shaped,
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
        // The marker is rendered from the empty definitions object each
        // document is built with, and occurs once.
        let (before, after) = text
            .split_once(marker)
            .expect("the document is rendered with an empty definitions object");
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

/// Write one document of an explicit schema request to `sink`, one definition
/// at a time, building the coverage relation alone.
///
/// The document is the one [`compile_schema_relation`](super::compile_schema_relation)
/// compiles, with its definitions in the order they are produced rather than
/// in key order: the definitions of the shapes' classes in shape order, then
/// the classes only the ontology names in key order, then `Annotation`,
/// `Node`, the value-vocabulary enumerations, the restriction fragments, the
/// shared literal definition and the shared field and catalog definitions.
/// JSON objects are unordered, so the document is the same schema, with the
/// same class shapes, field cardinalities, references and losses; each shared
/// field definition is written once and referenced by every class that uses
/// it. The memory the emission holds beyond the relation is one definition,
/// the keys of the definitions written, and the losses.
///
/// The request's [`coverage_memory_limit`](SchemaCompileRequest::coverage_memory_limit)
/// bounds the relation alone, since the schema is not held.
///
/// # Errors
///
/// As [`compile_schema_relation`](super::compile_schema_relation) without the
/// emission estimate, [`SchemaCompileError::Sink`] when the sink refuses a
/// write, and [`SchemaCompileError::DefinitionCollision`] when two definitions
/// share a key. After an error the sink holds an incomplete document, which the
/// caller discards.
pub fn stream_schema_relation<W: Write>(
    request: &SchemaCompileRequest<'_>,
    control: &mut purrdf_core::CanonicalizationControl<'_>,
    document: SchemaDocument,
    sink: &mut W,
) -> Result<SchemaStreamCompilation, SchemaCompileError> {
    let key = request.compilation_key(control)?;
    let surface = crate::schema_surface::build_form(request, CoverageForm::Relation)?;
    if let Some(limit) = request.coverage_memory_limit() {
        surface.relation.enforce(limit, 0)?;
    }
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
            &surface,
            &mut defs,
        )?,
    };
    defs.finish()?;
    Ok(SchemaStreamCompilation {
        losses,
        key,
        bytes: defs.bytes,
    })
}
