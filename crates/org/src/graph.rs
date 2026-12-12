// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use super::{Document, GraphFault, OrgError, Profile, analyze, bounded_append};
use purrdf_core::{
    ContentDigest, DatasetView, GraphMatch, RdfLiteral, TermRef,
    cover::{VerbatimSpan, reconstruct},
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
) -> Result<(), OrgError> {
    let value = builder.intern_literal_parts_with_memory(
        text,
        Some(XSD_STRING),
        None,
        None,
        &mut Memory::new(&mut Resident),
    )?;
    builder.push_quad(s, p, value, None)?;
    Ok(())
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
    let root = builder.intern_iri(doc.id())?;
    let source = builder.intern_iri(doc.source)?;
    let mut term = |local: &str| builder.intern_iri(&format!("{}{local}", profile.base));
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
    literal(&mut builder, root, digest, &doc.digest.to_hex())?;
    literal(&mut builder, root, identity, &doc.profile.to_hex())?;
    let size =
        builder.intern_literal(RdfLiteral::typed(doc.text.len().to_string(), XSD_INTEGER))?;
    builder.push_quad(root, length, size, None)?;
    let mut resident = Resident;
    let mut memory = Memory::new(&mut resident);
    let mut ids = Vec::new();
    for (index, node) in doc.nodes.iter().enumerate() {
        let subject = builder.intern_iri(&memory.format(&format_args!("{}#{index}", doc.id()))?)?;
        let kind = builder
            .intern_iri(&memory.format(&format_args!("{}{:?}", profile.base, node.kind))?)?;
        builder.push_quad(subject, ty, kind, None)?;
        builder.push_quad(subject, parent, node.parent.map_or(root, |i| ids[i]), None)?;
        memory.push(&mut ids, subject)?;
        for (p, n) in [
            (ordinal, index),
            (start, node.span.start),
            (end, node.span.end),
        ] {
            let number = builder.intern_literal(RdfLiteral::typed(n.to_string(), XSD_INTEGER))?;
            builder.push_quad(subject, p, number, None)?;
        }
        literal(
            &mut builder,
            subject,
            if node.line { verbatim } else { value },
            &doc.text[node.span.clone()],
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

    fn field(&self, s: TermId, local: &'static str) -> Result<TermRef<'a>, OrgError> {
        self.get(s, self.iri(&format!("{}{local}", self.base))?, local)
    }

    fn text(&self, s: TermId, local: &'static str, ty: &str) -> Result<&'a str, OrgError> {
        match self.field(s, local)? {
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

    fn number(&self, s: TermId, local: &'static str) -> Result<u32, OrgError> {
        let text = self.text(s, local, XSD_INTEGER)?;
        let value = text
            .parse::<u32>()
            .map_err(|_| OrgError::Graph(GraphFault::InvalidInteger(local)))?;
        if text != value.to_string() {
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
                let TermRef::Iri(ty) = expected.resolve(datatype) else {
                    return Err(OrgError::Graph(GraphFault::LiteralDatatype));
                };
                data.term_id_by_literal(lexical, ty, language, direction)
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
    let root = reader.iri(revision)?;
    let TermRef::Iri(source) = reader.field(root, "source")? else {
        return Err(OrgError::Graph(GraphFault::SourceNotIri));
    };
    if reader.text(root, "profile", XSD_STRING)? != profile.identity.to_hex() {
        return Err(OrgError::Graph(GraphFault::ProfileMismatch));
    }
    let length = reader.number(root, "byteLength")?;
    if length > profile.limits.bytes {
        return Err(OrgError::Limit("bytes", profile.limits.bytes as usize));
    }
    let digest = ContentDigest::from_hex(reader.text(root, "digest", XSD_STRING)?)
        .ok_or(OrgError::Graph(GraphFault::InvalidDigest))?;
    let verbatim = data.term_id_by_iri(&format!("{}verbatim", profile.base));
    let mut spans = Vec::new();
    let mut resident = Resident;
    let mut memory = Memory::new(&mut resident);
    let mut remaining = length as usize;
    for q in data.quads().filter(|q| Some(q.p) == verbatim) {
        if spans.len() >= profile.limits.nodes as usize {
            return Err(OrgError::Limit("nodes", profile.limits.nodes as usize));
        }
        let text = reader.text(q.s, "verbatim", XSD_STRING)?;
        remaining = remaining
            .checked_sub(text.len())
            .ok_or(OrgError::Graph(GraphFault::ExcessCover))?;
        memory.push(
            &mut spans,
            VerbatimSpan {
                byte_start: u64::from(reader.number(q.s, "byteStart")?),
                byte_end: u64::from(reader.number(q.s, "byteEnd")?),
                text,
                continues: None,
            },
        )?;
    }
    if remaining != 0 {
        return Err(OrgError::Graph(GraphFault::IncompleteCover));
    }
    let text = reconstruct(u64::from(length), &digest, &spans)?;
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
        let line = reader.iri(&format!("{}line", profile.base))?;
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
            let value = reader.text(q.o, "value", XSD_STRING)?;
            remaining = remaining
                .checked_sub(1)
                .and_then(|n| n.checked_sub(value.len()))
                .ok_or(OrgError::Limit("bytes", profile.limits.bytes as usize))?;
            if value.contains(['\n', '\r']) {
                return Err(OrgError::Graph(GraphFault::LineBreakInValue));
            }
            memory.push(&mut lines, (reader.number(q.o, "ordinal")?, kind, value))?;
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
    let mut actual = model.nodes.iter().filter(|n| n.line);
    for (_, kind, _) in lines {
        let node = actual
            .next()
            .ok_or(OrgError::Graph(GraphFault::MissingRenderedLine))?;
        if kind != format!("{}{:?}", profile.base, node.kind) {
            return Err(OrgError::Graph(GraphFault::RenderedTypeChanged));
        }
    }
    Ok(result)
}
