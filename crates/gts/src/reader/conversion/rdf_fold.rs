// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Source RDF statements before mapping or set union.

use purrdf_lex::cbor::StructuralItem;
use purrdf_lex::cbor::head;

use crate::reader_rows::TermIdBase;

use super::{
    rows::{self, Kind, Row},
    terms::{Failure, Finding, PendingTerms, SourceTerms},
};

#[derive(Clone, Copy)]
pub(super) enum RdfKind {
    Terms,
    Rows(Kind),
    Snapshot,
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

impl SourceRdf {
    pub(super) fn new(segment_offset: u64) -> Self {
        Self {
            segment: segment_offset,
            terms: SourceTerms::default(),
            statements: Vec::new(),
        }
    }

    pub(super) fn fold(
        &mut self,
        kind: RdfKind,
        payload: StructuralItem<'_>,
        offset: u64,
    ) -> Result<(), Failure> {
        match kind {
            RdfKind::Terms => self.terms.append(
                payload.array().ok_or(Finding::Payload)?,
                offset,
                self.segment,
                false,
            ),
            RdfKind::Rows(kind) => {
                let rows = rows::read(
                    payload.array().ok_or(Finding::Payload)?,
                    kind,
                    &self.terms,
                    TermIdBase(0),
                )?;
                self.statements.try_reserve(1)?;
                self.statements.push(FrameRows { offset, rows });
                Ok(())
            }
            RdfKind::Snapshot => self.snapshot(payload, offset),
        }
    }

    fn snapshot(&mut self, payload: StructuralItem<'_>, offset: u64) -> Result<(), Failure> {
        if payload.major() != head::MAP {
            return Err(Finding::Payload.into());
        }
        let mut issue = None;
        let pending = match payload.get("terms")? {
            None => PendingTerms::default(),
            Some(field) => match field.array() {
                Some(values) => self.terms.scan(values, offset, offset, true)?,
                None => {
                    retain_finding(&mut issue, Finding::Payload);
                    PendingTerms::default()
                }
            },
        };
        if let Some(term_finding) = pending.finding {
            retain_finding(&mut issue, term_finding);
        }
        if payload
            .get("blobs")?
            .is_some_and(|item| item.major() != head::MAP)
        {
            retain_finding(&mut issue, Finding::Payload);
        }
        let base = TermIdBase(self.terms.entries().len());
        let mut combined = Vec::new();
        for (name, kind) in [
            ("quads", Kind::Quad),
            ("reifies", Kind::Reifies),
            ("annot", Kind::Annotation),
        ] {
            let Some(field) = payload.get(name)? else {
                continue;
            };
            let Some(values) = field.array() else {
                retain_finding(&mut issue, Finding::Payload);
                continue;
            };
            match rows::read(values, kind, pending.view(&self.terms), base) {
                Ok(rows) if issue.is_none() => {
                    combined.try_reserve(rows.len())?;
                    combined.extend(rows);
                }
                Ok(_) => {}
                Err(Failure::Semantic(row_finding)) => retain_finding(&mut issue, row_finding),
                Err(error) => return Err(error),
            }
        }
        if let Some(issue) = issue {
            return Err(issue.into());
        }
        self.statements.try_reserve(1)?;
        self.terms.accept(pending)?;
        self.statements.push(FrameRows {
            offset,
            rows: combined,
        });
        Ok(())
    }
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
        assert!(rdf.terms.entries().is_empty());
        assert!(rdf.statements.is_empty());
        let valid = b"\xa1\x65terms\x81\xa1\x61k\x02";
        rdf.fold(RdfKind::Snapshot, item(valid), 26).unwrap();
        assert_eq!(rdf.terms.entries().len(), 1);
    }
}
