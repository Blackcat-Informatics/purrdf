// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Source RDF statements before mapping or set union.

use purrdf_lex::cbor::StructuralItem;
use purrdf_lex::cbor::head;

use crate::reader_rows::TermIdBase;

use super::{
    fields::FrameKind,
    layout::Layout,
    rows::{self, Kind, Row},
    terms::{Failure, Finding, PendingTerms, SourceTerms, TermView},
};

#[derive(Clone, Copy)]
pub(super) enum RdfKind {
    Terms,
    Rows(Kind),
    Snapshot,
}

impl RdfKind {
    pub(super) const fn from_frame(kind: FrameKind) -> Option<Self> {
        match kind {
            FrameKind::Terms => Some(Self::Terms),
            FrameKind::Quads => Some(Self::Rows(Kind::Quad)),
            FrameKind::Reifies => Some(Self::Rows(Kind::Reifies)),
            FrameKind::Annot => Some(Self::Rows(Kind::Annotation)),
            FrameKind::Snapshot => Some(Self::Snapshot),
            _ => None,
        }
    }
}

pub(super) struct FrameRows {
    pub(super) offset: u64,
    pub(super) rows: Vec<Row>,
}

pub(super) struct SourceRdf {
    segment: u64,
    pub(super) terms: SourceTerms,
    pub(super) statements: Vec<FrameRows>,
}

#[derive(Default)]
pub(super) struct RdfItem {
    pending: PendingTerms,
    rows: Option<Vec<Row>>,
    pub(super) finding: Option<Finding>,
}

impl SourceRdf {
    pub(super) fn new(segment_offset: u64) -> Self {
        Self {
            segment: segment_offset,
            terms: SourceTerms::default(),
            statements: Vec::new(),
        }
    }

    pub(super) fn inspect(
        &self,
        kind: RdfKind,
        payload: Option<StructuralItem<'_>>,
        offset: u64,
        collect: bool,
        layout: Option<&mut Layout>,
    ) -> Result<RdfItem, Failure> {
        let mut result = RdfItem::default();
        let Some(payload) = payload else {
            result.finding = Some(Finding::Payload);
            return Ok(result);
        };
        match kind {
            RdfKind::Terms => {
                if let Some(terms) = payload.array() {
                    result.pending = self.terms.scan(terms, offset, self.segment, false)?;
                    result.finding = result.pending.finding;
                } else {
                    result.finding = Some(Finding::Payload);
                }
            }
            RdfKind::Rows(kind) => {
                let (rows, finding) = scan_rows(
                    payload,
                    kind,
                    (&self.terms).into(),
                    TermIdBase(0),
                    collect,
                    layout,
                )?;
                result.rows = Some(rows);
                result.finding = finding;
            }
            RdfKind::Snapshot => return self.snapshot(payload, offset, collect, layout),
        }
        Ok(result)
    }

    pub(super) fn accept(&mut self, item: RdfItem, offset: u64) -> Result<(), Failure> {
        if let Some(finding) = item.finding {
            return Err(finding.into());
        }
        if item.rows.is_some() {
            self.statements.try_reserve(1)?;
        }
        self.terms.accept(item.pending)?;
        if let Some(rows) = item.rows {
            self.statements.push(FrameRows { offset, rows });
        }
        Ok(())
    }

    pub(super) fn retain_evidence(&mut self, item: RdfItem) -> Result<(), Failure> {
        self.terms.extend_evidence(item.pending)
    }

    fn snapshot(
        &self,
        payload: StructuralItem<'_>,
        offset: u64,
        collect: bool,
        mut layout: Option<&mut Layout>,
    ) -> Result<RdfItem, Failure> {
        let mut result = RdfItem::default();
        if payload.major() != head::MAP {
            result.finding = Some(Finding::Payload);
            return Ok(result);
        }
        if let Some(field) = payload.get("terms")? {
            if let Some(values) = field.array() {
                result.pending = self.terms.scan(values, offset, offset, true)?;
                result.finding = result.pending.finding;
            } else {
                result.finding = Some(Finding::Payload);
            }
        }
        if payload
            .get("blobs")?
            .is_some_and(|item| item.major() != head::MAP)
        {
            retain_finding(&mut result.finding, Finding::Payload);
        }
        let base = TermIdBase(self.terms.len());
        let mut combined = Vec::new();
        for (name, kind) in [
            ("quads", Kind::Quad),
            ("reifies", Kind::Reifies),
            ("annot", Kind::Annotation),
        ] {
            let Some(field) = payload.get(name)? else {
                continue;
            };
            let (rows, finding) = scan_rows(
                field,
                kind,
                result.pending.view(&self.terms),
                base,
                collect && result.finding.is_none(),
                layout.as_deref_mut(),
            )?;
            if let Some(finding) = finding {
                retain_finding(&mut result.finding, finding);
            }
            combined.try_reserve(rows.len())?;
            combined.extend(rows);
        }
        result.rows = Some(combined);
        Ok(result)
    }

    #[cfg(test)]
    pub(super) fn fold(
        &mut self,
        kind: RdfKind,
        payload: StructuralItem<'_>,
        offset: u64,
    ) -> Result<(), Failure> {
        let item = self.inspect(kind, Some(payload), offset, true, None)?;
        self.accept(item, offset)
    }
}

fn scan_rows(
    field: StructuralItem<'_>,
    kind: Kind,
    terms: TermView<'_>,
    base: TermIdBase,
    collect: bool,
    mut layout: Option<&mut Layout>,
) -> Result<(Vec<Row>, Option<Finding>), Failure> {
    let Some(values) = field.array() else {
        return Ok((Vec::new(), Some(Finding::Payload)));
    };
    rows::scan(values, kind, terms, base, collect, |row, terms| {
        if let Some(layout) = &mut layout {
            layout.describe(row, terms)?;
        }
        Ok(())
    })
}

fn retain_finding(result: &mut Option<Finding>, finding: Finding) {
    *result = Some(result.map_or(finding, |first| first.min(finding)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reader::conversion::SOURCE_LIMITS;

    fn item(bytes: &[u8]) -> StructuralItem<'_> {
        StructuralItem::parse(bytes, SOURCE_LIMITS).unwrap()
    }

    #[test]
    fn snapshot_folds_relative_occurrences_and_exposes_the_terms_to_following_frames() {
        let mut rdf = SourceRdf::new(0);
        rdf.fold(RdfKind::Terms, item(b"\x81\xa2\x61k\x00\x61v\x61r"), 8)
            .unwrap();
        let snapshot = b"\xa2\x65terms\x83\xa1\x61k\x02\xa2\x61k\x00\x61v\x61p\xa2\x61k\x01\x61v\x61x\x65quads\x81\x83\x00\x01\x02";
        rdf.fold(RdfKind::Snapshot, item(snapshot), 30).unwrap();
        rdf.fold(
            RdfKind::Rows(Kind::Quad),
            item(b"\x81\x83\x00\x02\x03"),
            118,
        )
        .unwrap();
        assert_eq!(rdf.statements[0].offset, 30);
        assert_eq!(
            rdf.statements[0].rows,
            [Row::Quad {
                terms: [1, 2, 3],
                graph: None
            }]
        );
        assert_eq!(
            rdf.statements[1].rows,
            [Row::Quad {
                terms: [0, 2, 3],
                graph: None
            }]
        );
    }

    #[test]
    fn snapshot_judges_references_before_sibling_shape_findings_without_committing_rows() {
        let mut rdf = SourceRdf::new(0);
        let invalid = b"\xa2\x65terms\x81\xa2\x61k\x02\x61v\xf6\x65quads\x81\x83\x01\x00\x00";
        assert!(matches!(
            rdf.fold(RdfKind::Snapshot, item(invalid), 20),
            Err(Failure::Semantic(Finding::Reference)),
        ));
        assert_eq!(rdf.terms.entries(), []);
        assert!(rdf.statements.is_empty());
        let valid = b"\xa1\x65terms\x81\xa1\x61k\x02";
        rdf.fold(RdfKind::Snapshot, item(valid), 26).unwrap();
        assert_eq!(rdf.terms.entries().len(), 1);
    }
}
