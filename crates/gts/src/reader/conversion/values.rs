// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Image of a carried CBOR value in the conversion graph.

use std::{borrow::Cow, fmt};

use purrdf_core::collections::{ListVocab, try_build_rdf_list};
use purrdf_iri::vocab::rdf;
use purrdf_lex::cbor::Value;
use purrdf_xsd::datatype::XSD_STRING;

use crate::v2::{FoldError, Line, RdfFold, Term, TermId, TypedValue};

use super::{
    blobs::{Blob, DigestField, HeldDigests},
    fields::{Frame, Header},
    map_rdf,
    rdf_fold::SourceRdf,
    rows::Row,
    suppress::{Directive, Selection, Target},
};

macro_rules! gtsc {
    ($name:literal) => {
        concat!("https://w3id.org/gts/conversion#", $name)
    };
}

// A valid source item always starts before the end of its addressed input.
// Its start cannot be this value, so no authored scope can alias this scope.
const GENERATED_SCOPE: u64 = u64::MAX;

#[derive(Debug)]
pub(super) enum Failure {
    Fold(FoldError),
    NodeCount,
    MissingSourceTerm(usize),
    SourceRdf(map_rdf::Failure),
}

thin_rust_error::variant_from!(Failure { Fold(FoldError), SourceRdf(map_rdf::Failure) });
thin_rust_error::error_sources!(Failure, Fold, SourceRdf);

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Fold(error) => error.fmt(f),
            Self::SourceRdf(error) => error.fmt(f),
            Self::NodeCount => {
                f.write_str("conversion graph exhausted its generated node identities")
            }
            Self::MissingSourceTerm(id) => write!(f, "no mapped source term for term note id {id}"),
        }
    }
}

struct Link<'a> {
    subject: TermId,
    predicate: TermId,
    value: &'a Value,
}

#[derive(Clone, Copy)]
enum ListPart<'a> {
    Term(TermId),
    Value(&'a Value),
}

pub(super) struct Vocabulary<'a> {
    fold: &'a mut RdfFold,
    graph: TermId,
    next: u64,
}

impl<'a> Vocabulary<'a> {
    pub(super) fn new(fold: &'a mut RdfFold) -> Result<Self, Failure> {
        let graph = generated(fold, 0)?;
        let mut result = Self {
            fold,
            graph,
            next: 1,
        };
        result.class(graph, gtsc!("Dataset"))?;
        Ok(result)
    }

    pub(super) fn emit(&mut self, value: &Value) -> Result<TermId, Failure> {
        let mut links = Vec::new();
        let root = self.node(value, &mut links)?;
        while let Some(Link {
            subject,
            predicate,
            value,
        }) = links.pop()
        {
            let object = self.node(value, &mut links)?;
            self.statement(subject, predicate, object)?;
        }
        Ok(root)
    }

    pub(super) fn rdf(&mut self, source: &SourceRdf) -> Result<Vec<TermId>, map_rdf::Failure> {
        map_rdf::segment(source, self.fold)
    }

    pub(super) fn row(&mut self, row: &Row, ids: &[TermId]) -> Result<Line, Failure> {
        Ok(map_rdf::line(row, ids, self.fold)?)
    }

    /// Describe a folded blob in the conversion graph. A held declaration
    /// node is returned to the caller so the reference fold can bind it.
    pub(super) fn blob(&mut self, blob: &Blob<'_>) -> Result<Option<TermId>, Failure> {
        let held = blob.held.is_some();
        if held && blob.representation.is_none() && blob.other.is_none() {
            return Ok(None);
        }
        let node = self.fresh()?;
        self.class(
            node,
            if held {
                gtsc!("BlobDeclaration")
            } else {
                gtsc!("ExternalBlob")
            },
        )?;
        match &blob.digest {
            DigestField::Bytes(digest) => {
                let value = self.fold.intern_literal_value(TypedValue::Octets(digest))?;
                self.relation(node, gtsc!("digest"), value)?;
            }
            DigestField::Text(text) => {
                let value = self.literal(text, XSD_STRING)?;
                self.relation(node, gtsc!("digestText"), value)?;
            }
        }
        for (predicate, text) in [
            (
                gtsc!("mediaType"),
                blob.media_type.as_deref().filter(|_| !held),
            ),
            (gtsc!("representation"), blob.representation.as_deref()),
        ] {
            if let Some(text) = text {
                let value = self.literal(text, XSD_STRING)?;
                self.relation(node, predicate, value)?;
            }
        }
        if let Some(other) = &blob.other {
            let value = self.emit(other)?;
            self.relation(node, gtsc!("pub"), value)?;
        }
        Ok(Some(node))
    }

    pub(super) fn directive(
        &mut self,
        directive: &Directive,
        segment: TermId,
        terms: &[TermId],
        digests: &HeldDigests,
    ) -> Result<(), Failure> {
        if !directive.has_image() {
            return Ok(());
        }
        let node = self.fresh()?;
        self.class(node, gtsc!("SuppressDirective"))?;
        self.relation(node, gtsc!("inSegment"), segment)?;
        let ordinal = self.integer(directive.ordinal)?;
        self.relation(node, gtsc!("frameOrdinal"), ordinal)?;
        if let Some(reason) = &directive.reason {
            let value = self.literal(reason, XSD_STRING)?;
            self.relation(node, gtsc!("reason"), value)?;
        }
        if let Some(author) = directive.author {
            self.relation(node, gtsc!("by"), map_rdf::mapped(terms, author)?)?;
        }
        self.extension(node, directive.extension.as_ref())?;
        for (ordinal, target) in directive.targets.iter().enumerate() {
            self.target(node, ordinal as u64, target, terms, digests)?;
        }
        Ok(())
    }

    fn target(
        &mut self,
        directive: TermId,
        ordinal: u64,
        target: &Target,
        terms: &[TermId],
        digests: &HeldDigests,
    ) -> Result<(), Failure> {
        let node = self.fresh()?;
        self.relation(directive, gtsc!("target"), node)?;
        self.class(node, gtsc!("SuppressTarget"))?;
        let ordinal = self.integer(ordinal)?;
        self.relation(node, gtsc!("targetOrdinal"), ordinal)?;
        let kind = match &target.selection {
            Selection::Term(id) | Selection::Reifier(id) => {
                self.relation(node, gtsc!("targetTerm"), map_rdf::mapped(terms, *id)?)?;
                if matches!(target.selection, Selection::Term(_)) {
                    "term"
                } else {
                    "reifier"
                }
            }
            Selection::Quad([s, p, o], graph) => {
                let triple = [
                    map_rdf::mapped(terms, *s)?,
                    map_rdf::mapped(terms, *p)?,
                    map_rdf::mapped(terms, *o)?,
                ];
                let triple = self.fold.intern_term(Term::Triple(triple))?;
                self.relation(node, gtsc!("targetTerm"), triple)?;
                if let Some(graph) = graph {
                    self.relation(node, gtsc!("targetGraph"), map_rdf::mapped(terms, *graph)?)?;
                }
                "quad"
            }
            Selection::Frame(digest) | Selection::Blob(digest) => {
                if let Some(bytes) = digests.bytes(digest) {
                    let value = self.fold.intern_literal_value(TypedValue::Octets(bytes))?;
                    self.relation(node, gtsc!("targetDigest"), value)?;
                } else if let DigestField::Text(text) = digest {
                    let value = self.literal(text, XSD_STRING)?;
                    self.relation(node, gtsc!("digestText"), value)?;
                }
                if matches!(target.selection, Selection::Frame(_)) {
                    "frame"
                } else {
                    "blob"
                }
            }
        };
        let name = self.literal(kind, XSD_STRING)?;
        self.relation(node, gtsc!("targetKind"), name)?;
        self.extension(node, target.extension.as_ref())
    }

    fn extension(&mut self, node: TermId, value: Option<&Value>) -> Result<(), Failure> {
        if let Some(value) = value {
            let value = self.emit(value)?;
            self.relation(node, gtsc!("extension"), value)?;
        }
        Ok(())
    }

    pub(super) fn segment(
        &mut self,
        header: &Header,
        ordinal: u64,
        own_meta: Option<&Value>,
    ) -> Result<TermId, Failure> {
        let segment = self.fresh()?;
        self.relation(self.graph, gtsc!("segment"), segment)?;
        self.class(segment, gtsc!("Segment"))?;
        let ordinal = self
            .fold
            .intern_literal_value(TypedValue::Integer(i128::from(ordinal)))?;
        self.relation(segment, gtsc!("ordinal"), ordinal)?;
        let profile = self.literal(&header.profile, XSD_STRING)?;
        self.relation(segment, gtsc!("profile"), profile)?;
        if let Some(layout) = &header.layout {
            let layout = self.literal(layout, XSD_STRING)?;
            self.relation(segment, gtsc!("layout"), layout)?;
        }
        for (name, value) in [
            (gtsc!("headerMeta"), header.meta.as_ref()),
            (gtsc!("headerExtension"), header.extension.as_ref()),
            (gtsc!("catalogExtension"), header.catalog_extension.as_ref()),
            (gtsc!("segmentMeta"), own_meta),
        ] {
            if let Some(value) = value {
                let object = self.emit(value)?;
                self.relation(segment, name, object)?;
            }
        }
        Ok(segment)
    }

    pub(super) fn frame(
        &mut self,
        frame: &Frame,
        segment: TermId,
        mapped_terms: &[TermId],
    ) -> Result<(), Failure> {
        if !frame.has_image() {
            return Ok(());
        }
        let node = self.fresh()?;
        self.class(node, gtsc!("Frame"))?;
        self.relation(node, gtsc!("inSegment"), segment)?;
        let ordinal = self.integer(frame.ordinal)?;
        self.relation(node, gtsc!("frameOrdinal"), ordinal)?;
        let name = self.literal(frame.kind.name(), XSD_STRING)?;
        self.relation(node, gtsc!("frameType"), name)?;
        for (name, value) in [
            (gtsc!("pub"), frame.public.as_ref()),
            (gtsc!("to"), frame.recipients.as_ref()),
            (gtsc!("extension"), frame.extension.as_ref()),
            (gtsc!("payloadExtension"), frame.payload_extension.as_ref()),
        ] {
            if let Some(value) = value {
                let object = self.emit(value)?;
                self.relation(node, name, object)?;
            }
        }
        for note in &frame.terms {
            let about = mapped_terms
                .get(note.term)
                .copied()
                .ok_or(Failure::MissingSourceTerm(note.term))?;
            let child = self.fresh()?;
            self.relation(node, gtsc!("termNote"), child)?;
            self.class(child, gtsc!("TermNote"))?;
            let index = self.integer(note.position as u64)?;
            self.relation(child, gtsc!("termIndex"), index)?;
            self.relation(child, gtsc!("termValue"), about)?;
            let value = self.emit(&note.keys)?;
            self.relation(child, gtsc!("termKeys"), value)?;
        }
        Ok(())
    }

    fn integer(&mut self, value: u64) -> Result<TermId, FoldError> {
        self.fold
            .intern_literal_value(TypedValue::Integer(i128::from(value)))
    }

    fn relation(
        &mut self,
        subject: TermId,
        predicate: &str,
        object: TermId,
    ) -> Result<(), FoldError> {
        let predicate = self.iri(predicate)?;
        self.statement(subject, predicate, object)
    }

    fn node<'v>(&mut self, value: &'v Value, links: &mut Vec<Link<'v>>) -> Result<TermId, Failure> {
        Ok(match value {
            Value::Text(text) => self.literal(text, XSD_STRING)?,
            Value::Integer(number) => self
                .fold
                .intern_literal_value(TypedValue::Integer(i128::from(*number)))?,
            Value::Bool(value) => self
                .fold
                .intern_literal_value(TypedValue::Boolean(*value))?,
            Value::Bytes(bytes) => self.fold.intern_literal_value(TypedValue::Octets(bytes))?,
            Value::Float(value) => {
                self.literal(&format!("{:016X}", value.to_bits()), gtsc!("Float64"))?
            }
            Value::Null => self.iri(gtsc!("Null"))?,
            Value::Simple(23) => self.iri(gtsc!("Undefined"))?,
            Value::Simple(code) => self.literal(&code.to_string(), gtsc!("Simple"))?,
            Value::Array(items) if items.is_empty() => self.iri(rdf::NIL)?,
            Value::Array(items) => self.list(items, links)?,
            Value::Map(entries) => self.map(entries, links)?,
            Value::Tag(tag, content) => {
                let node = self.fresh()?;
                self.class(node, gtsc!("Tagged"))?;
                let number = self
                    .fold
                    .intern_literal_value(TypedValue::Integer(i128::from(*tag)))?;
                let predicate = self.iri(gtsc!("tag"))?;
                self.statement(node, predicate, number)?;
                links.try_reserve(1).map_err(FoldError::from)?;
                links.push(Link {
                    subject: node,
                    predicate: self.iri(gtsc!("content"))?,
                    value: content,
                });
                node
            }
        })
    }

    fn list<'v>(
        &mut self,
        items: &'v [Value],
        links: &mut Vec<Link<'v>>,
    ) -> Result<TermId, Failure> {
        let vocab = ListVocab {
            first: ListPart::Term(self.iri(rdf::FIRST)?),
            rest: ListPart::Term(self.iri(rdf::REST)?),
            nil: ListPart::Term(self.iri(rdf::NIL)?),
        };
        let mut cells = Vec::new();
        cells
            .try_reserve_exact(items.len())
            .map_err(FoldError::from)?;
        for _ in items {
            cells.push(self.fresh()?);
        }
        links.try_reserve(items.len()).map_err(FoldError::from)?;
        let root = try_build_rdf_list(
            items.iter().map(ListPart::Value),
            &vocab,
            |index| Ok::<_, Failure>(ListPart::Term(cells[index])),
            |subject, predicate, object| -> Result<(), Failure> {
                let (ListPart::Term(subject), ListPart::Term(predicate)) = (subject, predicate)
                else {
                    unreachable!(
                        "the shared RDF list builder supplies term subjects and predicates"
                    )
                };
                match object {
                    ListPart::Term(object) => self.statement(subject, predicate, object)?,
                    ListPart::Value(value) => links.push(Link {
                        subject,
                        predicate,
                        value,
                    }),
                }
                Ok(())
            },
        )?;
        let ListPart::Term(root) = root else {
            unreachable!("a non-empty RDF list starts at an allocated term")
        };
        Ok(root)
    }

    fn map<'v>(
        &mut self,
        entries: &'v [(Value, Value)],
        links: &mut Vec<Link<'v>>,
    ) -> Result<TermId, Failure> {
        let root = self.fresh()?;
        self.class(root, gtsc!("Map"))?;
        let entry = self.iri(gtsc!("entry"))?;
        let key = self.iri(gtsc!("key"))?;
        let value = self.iri(gtsc!("value"))?;
        for (k, v) in entries {
            let node = self.fresh()?;
            self.statement(root, entry, node)?;
            links.try_reserve(2).map_err(FoldError::from)?;
            links.push(Link {
                subject: node,
                predicate: key,
                value: k,
            });
            links.push(Link {
                subject: node,
                predicate: value,
                value: v,
            });
        }
        Ok(root)
    }

    fn fresh(&mut self) -> Result<TermId, Failure> {
        let id = self.next;
        self.next = id.checked_add(1).ok_or(Failure::NodeCount)?;
        Ok(generated(self.fold, id)?)
    }

    fn iri(&mut self, iri: &str) -> Result<TermId, FoldError> {
        self.fold.intern_term(Term::Iri(Cow::Borrowed(iri)))
    }

    fn literal(&mut self, text: &str, datatype: &str) -> Result<TermId, FoldError> {
        let datatype = self.iri(datatype)?;
        self.fold.intern_term(Term::Typed {
            lexical: Cow::Borrowed(text),
            datatype,
        })
    }

    fn class(&mut self, subject: TermId, class: &str) -> Result<(), FoldError> {
        let predicate = self.iri(rdf::TYPE)?;
        let class = self.iri(class)?;
        self.statement(subject, predicate, class)
    }

    fn statement(
        &mut self,
        subject: TermId,
        predicate: TermId,
        object: TermId,
    ) -> Result<(), FoldError> {
        self.fold
            .add_line(Line::Quad([subject, predicate, object], Some(self.graph)))
    }
}

fn generated(fold: &mut RdfFold, id: u64) -> Result<TermId, FoldError> {
    fold.intern_term(Term::Blank {
        segment: GENERATED_SCOPE,
        label: Cow::Borrowed(&id.to_be_bytes()),
    })
}

impl thin_rust_error::StructuredError for Failure {
    thin_rust_error::error_visit! {
        Fold(cause) => "conversion-value-fold" { "cause" => Cause(cause) },
        NodeCount => "conversion-value-node-count" {},
        MissingSourceTerm(id) => "conversion-value-missing-source-term" {
            "id" => Unsigned(*id as u128),
        },
        SourceRdf(cause) => "conversion-value-source-rdf" { "cause" => Cause(cause) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reader::conversion::{ConversionItem, ConversionItems};
    use crate::v2::LiteralValue;

    #[test]
    fn conformance_values_keep_tags_float_bits_and_typed_entries_distinct() {
        let mut fold = RdfFold::default();
        let source = Value::Map(vec![
            (
                "tagged".into(),
                Value::Tag(2, Box::new(Value::Bytes(vec![3]))),
            ),
            (
                "float".into(),
                Value::Float(f64::from_bits(0xfff0_0000_2000_0000)),
            ),
            ("toggle".into(), Value::Bool(false)),
            ("undef".into(), Value::Simple(23)),
        ]);
        let (graph, root) = {
            let mut vocabulary = Vocabulary::new(&mut fold).unwrap();
            (vocabulary.graph, vocabulary.emit(&source).unwrap())
        };
        assert_ne!(graph, root);
        assert!(
            fold.lines()
                .all(|line| matches!(line, Line::Quad(_, Some(id)) if id == graph))
        );
        assert!(fold.terms().any(|term| matches!(
            term,
            Term::Typed { lexical, datatype }
                if lexical == "FFF0000020000000"
                    && matches!(fold.term(*datatype), Some(Term::Iri(iri)) if iri == gtsc!("Float64"))
        )));
        assert!(
            fold.terms()
                .any(|term| matches!(term, Term::Iri(iri) if iri == gtsc!("Tagged")))
        );
        assert!(
            fold.terms()
                .any(|term| matches!(term, Term::Iri(iri) if iri == gtsc!("Undefined")))
        );
        assert_eq!(fold.values().len(), 3);
        assert!(
            fold.values()
                .iter()
                .any(|(_, value)| matches!(value, LiteralValue::Integer(2)))
        );
        assert!(fold.values().iter().any(
            |(_, value)| matches!(value, LiteralValue::Octets(bytes) if bytes.as_ref() == [3])
        ));
        assert!(
            fold.values()
                .iter()
                .any(|(_, value)| matches!(value, LiteralValue::Boolean(false)))
        );
    }

    #[test]
    fn nested_source_lists_use_heap_work_and_retain_every_cell() {
        let length = 1026;
        let source = (0..length).fold(Value::Null, |item, _| Value::Array(vec![item]));
        let mut fold = RdfFold::default();
        Vocabulary::new(&mut fold).unwrap().emit(&source).unwrap();
        assert_eq!(fold.lines().count(), 2 * length + 1);
        assert_eq!(fold.values(), []);
    }

    #[test]
    fn segment_image_carries_extensions_and_default_profile_but_not_wire_structure() {
        let header = Value::Map(vec![
            ("gts".into(), "GTS".into()),
            ("v".into(), 1_u64.into()),
            ("layout".into(), "".into()),
            ("meta".into(), Value::Bool(true)),
            ("id".into(), "do not carry the identifier".into()),
            ("author".into(), "authored field".into()),
            (
                "cat".into(),
                Value::Map(vec![(
                    0_u64.into(),
                    Value::Map(vec![
                        ("name".into(), "do not carry the codec name".into()),
                        ("p".into(), "do not carry codec parameters".into()),
                        ("vendor".into(), "authored codec field".into()),
                    ]),
                )]),
            ),
        ]);
        let bytes = purrdf_lex::cbor::encode(&header);
        let Some(ConversionItem::Complete {
            fields,
            header: true,
            ..
        }) = ConversionItems::new(&bytes).next()
        else {
            panic!("source header");
        };
        let header = Header::read(fields).unwrap();
        let mut fold = RdfFold::default();
        let explicit_meta = Value::Map(vec![("x".into(), "segment metadata".into())]);
        let segment = Vocabulary::new(&mut fold)
            .unwrap()
            .segment(&header, 0, Some(&explicit_meta))
            .unwrap();
        assert!(fold.lines().any(|line| {
            let Line::Quad([subject, predicate, object], Some(_)) = line else { return false };
            subject == segment
                && matches!(fold.term(predicate), Some(Term::Iri(name)) if name == gtsc!("profile"))
                && matches!(fold.term(object), Some(Term::Typed { lexical, .. }) if lexical == "generic")
        }));
        for text in [
            "",
            "authored field",
            "authored codec field",
            "segment metadata",
        ] {
            assert!(
                fold.terms()
                    .any(|term| matches!(term, Term::Typed { lexical, .. } if lexical == text))
            );
        }
        assert!(!fold.terms().any(|term| matches!(term, Term::Typed { lexical, .. } if lexical.starts_with("do not carry"))));
    }

    #[test]
    fn snapshot_envelope_preserves_ignored_terms_and_only_the_content_of_frame_maps() {
        use super::super::{SOURCE_LIMITS, fields::FrameKind};
        use purrdf_lex::cbor::{self, StructuralItem};
        let fields = cbor::encode(&Value::Map(vec![
            ("t".into(), "snapshot".into()),
            ("id".into(), "not emitted".into()),
            ("sig".into(), "not emitted".into()),
            ("pub".into(), Value::Null),
            ("notice".into(), "frame extension".into()),
        ]));
        let payload = cbor::encode(&Value::Map(vec![
            (
                "terms".into(),
                Value::Array(vec![Value::Map(vec![
                    ("k".into(), 0_u64.into()),
                    ("v".into(), "not emitted as metadata".into()),
                    ("l".into(), "ignored language".into()),
                ])]),
            ),
            ("notice".into(), "payload extension".into()),
        ]));
        let fields = StructuralItem::parse(&fields, SOURCE_LIMITS).unwrap();
        let payload = StructuralItem::parse(&payload, SOURCE_LIMITS).unwrap();
        let frame = Frame::read(
            fields,
            Some(payload),
            FrameKind::from_name("snapshot").unwrap(),
            5,
            1,
        )
        .unwrap();
        let mut fold = RdfFold::default();
        let term = fold
            .intern_term(Term::Iri(Cow::Borrowed("urn:mapped")))
            .unwrap();
        let segment = fold
            .intern_term(Term::Iri(Cow::Borrowed("urn:source-segment")))
            .unwrap();
        Vocabulary::new(&mut fold)
            .unwrap()
            .frame(&frame, segment, &[segment, term])
            .unwrap();
        assert!(fold.lines().any(|line| matches!(
            line, Line::Quad([_, predicate, object], Some(_))
                if object == term && matches!(fold.term(predicate), Some(Term::Iri(name)) if name == gtsc!("termValue"))
        )));
        for text in ["frame extension", "payload extension", "ignored language"] {
            assert!(
                fold.terms()
                    .any(|term| matches!(term, Term::Typed { lexical, .. } if lexical == text))
            );
        }
        assert!(!fold.terms().any(
            |term| matches!(term, Term::Typed { lexical, .. } if lexical.starts_with("not emitted"))
        ));
    }
}
