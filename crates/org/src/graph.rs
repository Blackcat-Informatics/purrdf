// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use super::{Document, GraphFault, OrgError, Profile, analyze, bounded_append};
use purrdf_core::{
    ContentDigest, DatasetView, GraphMatch, TermRef,
    cover::{VerbatimSpan, reconstruct_with_memory},
    ir::{RdfDataset, RdfDatasetBuilder, TermId},
    vocab::rdf::TYPE,
};
use purrdf_lex::allocation::{Memory, Resident};
use purrdf_xsd::datatype::{XSD_INTEGER, XSD_STRING};
use std::sync::Arc;

fn literal(
    builder: &mut RdfDatasetBuilder,
    s: TermId,
    p: TermId,
    text: &str,
    memory: &mut Memory<'_, Resident>,
) -> Result<(), OrgError> {
    let value =
        builder.intern_literal_parts_with_memory(text, Some(XSD_STRING), None, None, memory)?;
    builder.push_quad(s, p, value, None)?;
    Ok(())
}

/// Intern a canonical XSD integer without allocating outside the account.
fn integer(
    builder: &mut RdfDatasetBuilder,
    value: usize,
    memory: &mut Memory<'_, Resident>,
) -> Result<TermId, OrgError> {
    let text = memory.format(&value)?;
    let term =
        builder.intern_literal_parts_with_memory(&text, Some(XSD_INTEGER), None, None, memory);
    memory.release_string(text)?;
    Ok(term?)
}

/// Project one document into a self-contained RDF 1.2 default graph.
///
/// # Errors
/// Rejects a profile mismatch and preserves RDF builder and allocation refusals.
pub fn project(doc: &Document<'_>, profile: &Profile<'_>) -> Result<Arc<RdfDataset>, OrgError> {
    if doc.profile != profile.identity {
        return Err(OrgError::Stale);
    }
    let mut builder = RdfDatasetBuilder::new();
    let mut resident = Resident;
    let mut memory = Memory::new(&mut resident);
    let root = builder.intern_iri(doc.id())?;
    let source = builder.intern_iri(doc.source)?;
    let mut term = |local: &str| -> Result<TermId, OrgError> {
        let iri = memory.format(&format_args!("{}{local}", profile.base))?;
        let id = builder.intern_iri(&iri)?;
        memory.release_string(iri)?;
        Ok(id)
    };
    let class = term("Document")?;
    let origin = term("source")?;
    let length = term("byteLength")?;
    let digest = term("digest")?;
    let identity = term("profile")?;
    let parent = term("parent")?;
    let ordinal = term("ordinal")?;
    let start = term("byteStart")?;
    let end = term("byteEnd")?;
    let verbatim = term("verbatim")?;
    let value = term("value")?;
    let ty = builder.intern_iri(TYPE)?;
    builder.push_quad(root, ty, class, None)?;
    builder.push_quad(root, origin, source, None)?;
    for (p, hash) in [(digest, &doc.digest), (identity, &doc.profile)] {
        let hex = memory.format(&format_args!("{hash}"))?;
        literal(&mut builder, root, p, &hex, &mut memory)?;
        memory.release_string(hex)?;
    }
    let size = integer(&mut builder, doc.text.len(), &mut memory)?;
    builder.push_quad(root, length, size, None)?;
    let mut ids = Vec::new();
    for (index, node) in doc.nodes.iter().enumerate() {
        let iri = memory.format(&format_args!("{}#{index}", doc.id()))?;
        let subject = builder.intern_iri(&iri)?;
        memory.release_string(iri)?;
        let iri = memory.format(&format_args!("{}{}", profile.base, node.kind.name()))?;
        let kind = builder.intern_iri(&iri)?;
        memory.release_string(iri)?;
        builder.push_quad(subject, ty, kind, None)?;
        builder.push_quad(subject, parent, node.parent.map_or(root, |i| ids[i]), None)?;
        memory.push(&mut ids, subject)?;
        for (p, n) in [
            (ordinal, index),
            (start, node.span.start),
            (end, node.span.end),
        ] {
            let number = integer(&mut builder, n, &mut memory)?;
            builder.push_quad(subject, p, number, None)?;
        }
        literal(
            &mut builder,
            subject,
            if node.line { verbatim } else { value },
            &doc.text[node.span.clone()],
            &mut memory,
        )?;
    }
    Ok(builder.freeze()?)
}

struct Reader<'a> {
    data: &'a RdfDataset,
    base: &'a str,
}

impl<'a> Reader<'a> {
    fn open(data: &'a RdfDataset, profile: &Profile<'a>) -> Result<Self, OrgError> {
        let fault = |f| Err(OrgError::Graph(f));
        if data.named_graphs().next().is_some() || data.quads().any(|q| q.g.is_some()) {
            return fault(GraphFault::NamedGraph);
        }
        if data.reifier_quads().next().is_some() {
            return fault(GraphFault::Reifier);
        }
        if data.annotation_quads().next().is_some() {
            return fault(GraphFault::Annotation);
        }
        Ok(Self {
            data,
            base: profile.base,
        })
    }

    fn iri(&self, text: &str) -> Result<TermId, OrgError> {
        self.data
            .term_id_by_iri(text)
            .ok_or(OrgError::Graph(GraphFault::MissingTerm))
    }

    fn get(&self, s: TermId, p: TermId, name: &'static str) -> Result<TermRef<'a>, OrgError> {
        let mut facts =
            DatasetView::quads_for_pattern(self.data, Some(s), Some(p), None, GraphMatch::Default);
        let row = facts
            .next()
            .ok_or(OrgError::Graph(GraphFault::MissingField(name)))?;
        if facts.next().is_some() {
            return Err(OrgError::Graph(GraphFault::ConflictingField(name)));
        }
        Ok(self.data.resolve(row.o))
    }

    /// Resolve `base` followed by `local`.
    fn local(&self, memory: &mut Memory<'_, Resident>, local: &str) -> Result<TermId, OrgError> {
        let iri = memory.format(&format_args!("{}{local}", self.base))?;
        let found = self.iri(&iri);
        memory.release_string(iri)?;
        found
    }

    fn field(
        &self,
        memory: &mut Memory<'_, Resident>,
        s: TermId,
        local: &'static str,
    ) -> Result<TermRef<'a>, OrgError> {
        self.get(s, self.local(memory, local)?, local)
    }

    fn text(
        &self,
        memory: &mut Memory<'_, Resident>,
        s: TermId,
        local: &'static str,
        ty: &str,
    ) -> Result<&'a str, OrgError> {
        match self.field(memory, s, local)? {
            TermRef::Literal {
                lexical,
                datatype,
                language: None,
                direction: None,
            } if matches!(self.data.resolve(datatype), TermRef::Iri(iri) if iri == ty) => {
                Ok(lexical)
            }
            _ => Err(OrgError::Graph(GraphFault::FieldType(local))),
        }
    }

    fn number(
        &self,
        memory: &mut Memory<'_, Resident>,
        s: TermId,
        local: &'static str,
    ) -> Result<u32, OrgError> {
        let text = self.text(memory, s, local, XSD_INTEGER)?;
        let value = text
            .parse::<u32>()
            .map_err(|cause| OrgError::Integer(local, cause))?;
        let canonical = memory.format(&value)?;
        let same = text == canonical;
        memory.release_string(canonical)?;
        if !same {
            return Err(OrgError::Graph(GraphFault::NoncanonicalInteger(local)));
        }
        Ok(value)
    }
}

fn compare(data: &RdfDataset, expected: &RdfDataset) -> Result<(), OrgError> {
    if data.quad_count() != expected.quad_count() {
        return Err(OrgError::Graph(GraphFault::StatementCount));
    }
    let id = |term| {
        match expected.resolve(term) {
            TermRef::Iri(iri) => data.term_id_by_iri(iri),
            TermRef::Literal {
                lexical,
                datatype,
                language,
                direction,
            } => {
                // The regenerated projection types every literal with an IRI.
                match expected.resolve(datatype) {
                    TermRef::Iri(ty) => data.term_id_by_literal(lexical, ty, language, direction),
                    _ => None,
                }
            }
            _ => None,
        }
        .ok_or(OrgError::Graph(GraphFault::MissingReparsedTerm))
    };
    for q in expected.quads() {
        let mut rows = DatasetView::quads_for_pattern(
            data,
            Some(id(q.s)?),
            Some(id(q.p)?),
            Some(id(q.o)?),
            GraphMatch::Default,
        );
        if rows.next().is_none() {
            return Err(OrgError::Graph(GraphFault::InconsistentStatement));
        }
    }
    Ok(())
}

/// Recover a revision from its isolated carrier graph without access to source bytes.
///
/// # Errors
/// Refuses inconsistent or missing metadata, foreign statements, coverage gaps,
/// wrong datatypes, digest or identity changes, reparse differences and limits.
pub fn decode_document(
    data: &RdfDataset,
    revision: &str,
    profile: &Profile<'_>,
) -> Result<String, OrgError> {
    let reader = Reader::open(data, profile)?;
    let mut resident = Resident;
    let mut memory = Memory::new(&mut resident);
    let root = reader.iri(revision)?;
    let TermRef::Iri(source) = reader.field(&mut memory, root, "source")? else {
        return Err(OrgError::Graph(GraphFault::SourceNotIri));
    };
    let recorded = reader.text(&mut memory, root, "profile", XSD_STRING)?;
    let expected = memory.format(&format_args!("{}", profile.identity))?;
    let same = recorded == expected;
    memory.release_string(expected)?;
    if !same {
        return Err(OrgError::Graph(GraphFault::ProfileMismatch));
    }
    let length = reader.number(&mut memory, root, "byteLength")?;
    if length > profile.limits.bytes {
        return Err(OrgError::Limit("bytes", profile.limits.bytes as usize));
    }
    let digest = ContentDigest::from_hex(reader.text(&mut memory, root, "digest", XSD_STRING)?)
        .ok_or(OrgError::Graph(GraphFault::InvalidDigest))?;
    let verbatim = match reader.local(&mut memory, "verbatim") {
        Ok(term) => Some(term),
        // Without the predicate no line statement exists; coverage then fails.
        Err(OrgError::Graph(GraphFault::MissingTerm)) => None,
        Err(other) => return Err(other),
    };
    let mut spans = Vec::new();
    let mut remaining = length as usize;
    for q in data.quads().filter(|q| Some(q.p) == verbatim) {
        if spans.len() >= profile.limits.nodes as usize {
            return Err(OrgError::Limit("nodes", profile.limits.nodes as usize));
        }
        let text = reader.text(&mut memory, q.s, "verbatim", XSD_STRING)?;
        remaining = remaining
            .checked_sub(text.len())
            .ok_or(OrgError::Graph(GraphFault::ExcessCover))?;
        let byte_start = u64::from(reader.number(&mut memory, q.s, "byteStart")?);
        let byte_end = u64::from(reader.number(&mut memory, q.s, "byteEnd")?);
        memory.push(
            &mut spans,
            VerbatimSpan {
                byte_start,
                byte_end,
                text,
                continues: None,
            },
        )?;
    }
    if remaining != 0 {
        return Err(OrgError::Graph(GraphFault::IncompleteCover));
    }
    let text = reconstruct_with_memory(u64::from(length), &digest, &spans, &mut memory)?;
    let doc = analyze(source, text.as_bytes(), profile)?;
    if doc.id() != revision {
        return Err(OrgError::Graph(GraphFault::RevisionMismatch));
    }
    compare(data, project(&doc, profile)?.as_ref())?;
    Ok(text)
}

/// Render a fresh notebook from an authored graph of ordered, typed lines
/// with LF endings. It creates; it never edits. An existing revision changes
/// through [`Document::edit`], which preserves every untouched byte.
/// Each source-to-line edge requires a zero-based ordinal, RDF type and a
/// value without line breaks. An empty graph denotes an empty source.
///
/// # Errors
/// Refuses extra data, duplicate or missing ordinals, line or type injection,
/// invalid source identity, storage failure and limit violations.
pub fn author(data: &RdfDataset, source: &str, profile: &Profile<'_>) -> Result<String, OrgError> {
    let reader = Reader::open(data, profile)?;
    let mut resident = Resident;
    let mut memory = Memory::new(&mut resident);
    let mut lines = Vec::new();
    let mut remaining = profile.limits.bytes as usize;
    if data.quad_count() != 0 {
        let root = reader.iri(source)?;
        let line = reader.local(&mut memory, "line")?;
        let ty = reader.iri(TYPE)?;
        for q in
            DatasetView::quads_for_pattern(data, Some(root), Some(line), None, GraphMatch::Default)
        {
            if lines.len() >= profile.limits.nodes as usize {
                return Err(OrgError::Limit("nodes", profile.limits.nodes as usize));
            }
            let TermRef::Iri(kind) = reader.get(q.o, ty, "type")? else {
                return Err(OrgError::Graph(GraphFault::LineTypeNotIri));
            };
            let value = reader.text(&mut memory, q.o, "value", XSD_STRING)?;
            remaining = remaining
                .checked_sub(1)
                .and_then(|n| n.checked_sub(value.len()))
                .ok_or(OrgError::Limit("bytes", profile.limits.bytes as usize))?;
            if value.contains(['\n', '\r']) {
                return Err(OrgError::Graph(GraphFault::LineBreakInValue));
            }
            let ordinal = reader.number(&mut memory, q.o, "ordinal")?;
            memory.push(&mut lines, (ordinal, kind, value))?;
        }
        if lines.len().checked_mul(4) != Some(data.quad_count()) {
            return Err(OrgError::Graph(GraphFault::DraftStatements));
        }
    }
    lines.sort_unstable_by_key(|line| line.0);
    let mut result = String::new();
    for (i, &(position, _, value)) in lines.iter().enumerate() {
        if position as usize != i {
            return Err(OrgError::Graph(GraphFault::NoncontiguousOrdinals));
        }
        bounded_append(&mut result, value, profile, &mut memory)?;
        bounded_append(&mut result, "\n", profile, &mut memory)?;
    }
    let model = analyze(source, result.as_bytes(), profile)?;
    // Every value is free of line breaks and ends in one LF, so the rendered
    // text has exactly one physical line per draft line, in order.
    let actual = model.nodes.iter().filter(|n| n.line);
    for ((_, kind, _), node) in lines.into_iter().zip(actual) {
        let expected = memory.format(&format_args!("{}{}", profile.base, node.kind.name()))?;
        let same = kind == expected;
        memory.release_string(expected)?;
        if !same {
            return Err(OrgError::Graph(GraphFault::RenderedTypeChanged));
        }
    }
    Ok(result)
}
