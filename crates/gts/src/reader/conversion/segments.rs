// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Segment-local source statements, metadata and frame envelope records.

use std::fmt;

use purrdf_lex::cbor::{StructuralItem, Value, head};

use super::{
    fields::{Frame, FrameKind, Header},
    layout::Layout,
    metadata::{Keys, Metadata},
    rdf_fold::{FrameRows, RdfItem, RdfKind, SourceRdf},
    suppress::Directive,
    terms::{Failure, Finding, SourceTerms, keep},
    values::{self, Vocabulary},
};

pub(super) struct Segment {
    ordinal: u64,
    header: Header,
    meta: Metadata,
    pub(super) rdf: SourceRdf,
    frames: Vec<Frame>,
    directives: Vec<Directive>,
}

pub(super) struct FrameItem {
    frame: Option<Frame>,
    directive: Option<Directive>,
    rdf: RdfItem,
    metadata: Option<Vec<(Value, Value)>>,
    pub(super) issue: Option<Finding>,
}

impl Segment {
    pub(super) fn new(
        ordinal: u64,
        offset: u64,
        fields: StructuralItem<'_>,
    ) -> Result<Self, Failure> {
        Ok(Self {
            ordinal,
            header: Header::read(fields)?,
            meta: Metadata::default(),
            rdf: SourceRdf::new(offset),
            frames: Vec::new(),
            directives: Vec::new(),
        })
    }

    /// Record the RDF and metadata evidence of a source frame. Blob and
    /// suppression declarations have their own file-wide fold. This method
    /// preserves their frame envelopes without deciding what they refer to.
    pub(super) fn inspect(
        &self,
        kind: FrameKind,
        offset: u64,
        fields: StructuralItem<'_>,
        payload: Option<StructuralItem<'_>>,
        layout: Option<&mut Layout>,
    ) -> Result<FrameItem, Failure> {
        let mut issue = (kind == FrameKind::Index
            && payload.is_none_or(|item| item.major() != head::MAP))
        .then_some(Finding::Payload);
        let frame = self.frame_content(kind, fields, payload);
        let frame = keep(&mut issue, frame)?;
        let directive = if kind == FrameKind::Suppress {
            keep(
                &mut issue,
                payload
                    .ok_or_else(|| Finding::FrameShape.into())
                    .and_then(|item| {
                        Directive::read(item, self.frames.len() as u64, (&self.rdf.terms).into())
                    }),
            )?
        } else {
            None
        };
        let rdf = if let Some(rdf) = RdfKind::from_frame(kind) {
            let rdf = self
                .rdf
                .inspect(rdf, payload, offset, issue.is_none(), layout)?;
            if let Some(finding) = rdf.finding {
                keep::<()>(&mut issue, Err(finding.into()))?;
            }
            rdf
        } else {
            RdfItem::default()
        };
        let metadata = match kind {
            FrameKind::Meta => keep(
                &mut issue,
                payload.ok_or_else(|| Finding::FrameShape.into()),
            )?,
            FrameKind::Snapshot => payload.map(|item| item.get("meta")).transpose()?.flatten(),
            _ => None,
        }
        .map(|meta| Metadata::read(meta, Keys::Text))
        .transpose();
        let metadata = keep(&mut issue, metadata)?.flatten();
        Ok(FrameItem {
            frame,
            directive,
            rdf,
            metadata,
            issue,
        })
    }

    pub(super) fn accept(
        &mut self,
        item: FrameItem,
        offset: u64,
        observe_layout: bool,
    ) -> Result<(), Failure> {
        if let Some(issue) = item.issue {
            if observe_layout {
                self.rdf.retain_evidence(item.rdf)?;
            }
            return Err(issue.into());
        }
        self.frames.try_reserve(1)?;
        if item.directive.is_some() {
            self.directives.try_reserve(1)?;
        }
        self.rdf.accept(item.rdf, offset)?;
        if let Some(metadata) = item.metadata {
            self.meta.merge_entries(metadata)?;
        }
        if let Some(directive) = item.directive {
            self.directives.push(directive);
        }
        if let Some(frame) = item.frame {
            self.frames.push(frame);
        }
        Ok(())
    }

    #[cfg(test)]
    fn observe(
        &mut self,
        kind: FrameKind,
        offset: u64,
        fields: StructuralItem<'_>,
        payload: Option<StructuralItem<'_>>,
    ) -> Result<(), Failure> {
        let item = self.inspect(kind, offset, fields, payload, None)?;
        self.accept(item, offset, false)
    }

    fn frame_content(
        &self,
        kind: FrameKind,
        fields: StructuralItem<'_>,
        payload: Option<StructuralItem<'_>>,
    ) -> Result<Frame, Failure> {
        Frame::read(
            fields,
            payload,
            kind,
            self.frames.len() as u64,
            self.rdf.terms.entries().len(),
        )
    }

    /// Map the segment node and each source RDF occurrence. The caller uses
    /// the returned term map for the segment's suppression directives.
    pub(super) fn map(self, vocabulary: &mut Vocabulary<'_>) -> Result<MapResult, MapFailure> {
        let terms = vocabulary.rdf(&self.rdf).map_err(values::Failure::from)?;
        let metadata = self.meta.into_entries()?;
        let metadata = (!metadata.is_empty()).then_some(Value::Map(metadata));
        let node = vocabulary.segment(&self.header, self.ordinal, metadata.as_ref())?;
        for frame in &self.frames {
            vocabulary.frame(frame, node, &terms)?;
        }
        Ok(MapResult {
            node,
            terms,
            directives: self.directives,
            statements: self.rdf.statements,
            source_terms: self.rdf.terms,
        })
    }
}

pub(super) struct MapResult {
    pub(super) node: crate::v2::TermId,
    pub(super) terms: Vec<crate::v2::TermId>,
    pub(super) directives: Vec<Directive>,
    pub(super) statements: Vec<FrameRows>,
    pub(super) source_terms: SourceTerms,
}

#[derive(Debug)]
pub(super) enum MapFailure {
    Source(Failure),
    Value(values::Failure),
}

thin_rust_error::variant_from!(MapFailure { Source(Failure), Value(values::Failure) });
thin_rust_error::error_sources!(MapFailure, Source, Value);

impl fmt::Display for MapFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Source(error) => error.fmt(f),
            Self::Value(error) => error.fmt(f),
        }
    }
}

impl thin_rust_error::StructuredError for MapFailure {
    thin_rust_error::error_visit! {
        Source(cause) => "conversion-map-source" { "cause" => Cause(cause) },
        Value(cause) => "conversion-map-value" { "cause" => Cause(cause) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reader::{
        conversion::{
            ConversionItem, ConversionItems, ConversionPayload, SOURCE_LIMITS, blobs::HeldDigests,
            catalog, decode_payload,
        },
        payload::FixedTransformAdmission,
    };
    use crate::v2::{Line, RdfFold, Term};
    use crate::writer::{FrameOptions, Writer};

    #[test]
    fn index_payload_shape_fails_as_unreadable_instead_of_unrepresentable() {
        let header = StructuralItem::parse(b"\xa0", SOURCE_LIMITS).unwrap();
        let fields = StructuralItem::parse(b"\xa1\x61t\x65index", SOURCE_LIMITS).unwrap();
        let mut segment = Segment::new(0, 0, header).unwrap();
        let scalar = StructuralItem::parse(b"\x01", SOURCE_LIMITS).unwrap();
        for payload in [None, Some(scalar)] {
            assert!(matches!(
                segment.observe(FrameKind::Index, 1, fields, payload),
                Err(Failure::Semantic(Finding::Payload))
            ));
        }
        segment
            .observe(FrameKind::Index, 1, fields, Some(header))
            .unwrap();
    }

    #[test]
    fn transformed_snapshot_feeds_source_rows_and_merged_metadata_to_one_conversion_graph() {
        let mut writer = Writer::new("generic");
        let meta = |value: &str| Value::Map(vec![("message".into(), value.into())]);
        writer.add_frame("meta", Some(meta("overwritten")), None, None, None);
        let payload = Value::Map(vec![
            (
                "terms".into(),
                Value::Array(
                    ["urn:s", "urn:p", "urn:o"]
                        .map(|iri| {
                            Value::Map(vec![("k".into(), 0_u64.into()), ("v".into(), iri.into())])
                        })
                        .into(),
                ),
            ),
            (
                "quads".into(),
                Value::Array(vec![Value::Array(vec![
                    0_u64.into(),
                    1_u64.into(),
                    2_u64.into(),
                ])]),
            ),
            ("meta".into(), meta("kept")),
        ]);
        writer
            .add_frame_with_options(
                "snapshot",
                FrameOptions {
                    payload: Some(payload),
                    pub_meta: Some("envelope".into()),
                    transform: vec!["zstd".into()],
                    ..FrameOptions::default()
                },
            )
            .unwrap();
        writer.add_frame(
            "suppress",
            Some(Value::Map(vec![
                ("reason".into(), "snapshot row".into()),
                (
                    "targets".into(),
                    Value::Array(vec![Value::Map(vec![
                        ("kind".into(), "quad".into()),
                        (
                            "q".into(),
                            Value::Array(vec![0_u64.into(), 1_u64.into(), 2_u64.into()]),
                        ),
                        ("digest".into(), "extension, not another selection".into()),
                    ])]),
                ),
            ])),
            None,
            None,
            None,
        );
        let bytes = writer.into_bytes();
        let mut items = ConversionItems::new(&bytes);
        let Some(ConversionItem::Complete {
            fields,
            header: true,
            extent,
            ..
        }) = items.next()
        else {
            panic!("source header");
        };
        let catalog = catalog(fields).unwrap();
        let mut segment = Segment::new(0, extent.start, fields).unwrap();
        while let Some(item) = items.next() {
            let ConversionItem::Complete {
                fields,
                header: false,
                extent,
                ..
            } = item
            else {
                panic!("source frame");
            };
            let name = fields.get("t").unwrap().unwrap().decode().unwrap();
            let kind = FrameKind::from_name(name.as_text().unwrap()).unwrap();
            let payload = decode_payload(
                fields,
                &catalog,
                false,
                &mut FixedTransformAdmission::new(4096),
            )
            .unwrap();
            let decoded = match &payload {
                ConversionPayload::Inline(item) => *item,
                ConversionPayload::Transformed(bytes) => {
                    Some(StructuralItem::parse(bytes, SOURCE_LIMITS).unwrap())
                }
                ConversionPayload::Blob(_) => panic!("RDF frame is not a blob"),
            };
            segment
                .observe(kind, extent.start, fields, decoded)
                .unwrap();
        }
        let mut fold = RdfFold::default();
        let mut vocabulary = Vocabulary::new(&mut fold).unwrap();
        let mapped = segment.map(&mut vocabulary).unwrap();
        assert_eq!(mapped.directives.len(), 1);
        let mut digests = HeldDigests::default();
        for directive in &mapped.directives {
            directive.hold(&mut digests).unwrap();
            vocabulary
                .directive(directive, mapped.node, &mapped.terms, &digests)
                .unwrap();
        }
        assert_eq!(mapped.terms.len(), 3);
        assert!(fold.terms().any(|term| matches!(
            term, Term::Triple(ids) if ids.as_slice() == mapped.terms
        )));
        assert!(fold.lines().any(|line| matches!(
            line, Line::Quad(terms, None) if terms.as_slice() == mapped.terms
        )));
        assert!(matches!(fold.term(mapped.node), Some(Term::Blank { .. })));
        assert!(
            fold.terms()
                .any(|term| matches!(term, Term::Typed { lexical, .. } if lexical == "kept"))
        );
        assert!(
            fold.terms()
                .any(|term| matches!(term, Term::Typed { lexical, .. } if lexical == "envelope"))
        );
        assert!(
            !fold.terms().any(
                |term| matches!(term, Term::Typed { lexical, .. } if lexical == "overwritten")
            )
        );
    }
}
