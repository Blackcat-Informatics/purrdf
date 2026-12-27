// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Mapping source RDF occurrences into the constructed GTS fold.

use std::{borrow::Cow, fmt, num::NonZeroU64};

use crate::v2::{FoldError, Line, RdfFold, Term, TermId};

use super::{
    rdf_fold::SourceRdf,
    rows::Row,
    terms::{Blank, SourceTerm},
};

#[derive(Debug)]
pub(super) enum Failure {
    Fold(FoldError),
    MissingSourceTerm(usize),
}

thin_rust_error::variant_from!(Failure { Fold(FoldError) });
thin_rust_error::error_sources!(Failure, Fold);

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Fold(error) => error.fmt(f),
            Self::MissingSourceTerm(id) => {
                write!(f, "no mapped source term for dictionary id {id}")
            }
        }
    }
}

/// Map segment-local IDs into the shared result dictionary. The caller keeps
/// the map for source row visibility and suppression targets after the union.
pub(super) fn segment(source: &SourceRdf, fold: &mut RdfFold) -> Result<Vec<TermId>, Failure> {
    let entries = source.terms.entries();
    let mut ids = Vec::new();
    ids.try_reserve_exact(entries.len())
        .map_err(FoldError::from)?;
    let mut string = None;
    for entry in entries {
        let term = match &entry.term {
            SourceTerm::Iri(value) => Term::Iri(Cow::Borrowed(value)),
            SourceTerm::Blank { scope, label } => Term::Blank {
                segment: *scope,
                label: Cow::Owned(blank_label(label)?),
            },
            SourceTerm::Literal {
                lexical,
                datatype,
                language,
                direction,
            } => {
                let lexical = Cow::Borrowed(lexical.as_str());
                if let Some(language) = language {
                    Term::Language {
                        lexical,
                        language: Cow::Borrowed(language),
                        direction: *direction,
                    }
                } else {
                    let datatype = if let Some(id) = datatype {
                        mapped(&ids, *id)?
                    } else if let Some(string) = string {
                        string
                    } else {
                        let id = fold.intern_term(Term::Iri(Cow::Borrowed(
                            purrdf_xsd::datatype::XSD_STRING,
                        )))?;
                        string = Some(id);
                        id
                    };
                    Term::Typed { lexical, datatype }
                }
            }
            SourceTerm::Triple(triple) => Term::Triple(map_triple(&ids, *triple)?),
        };
        ids.push(fold.intern_term(term)?);
    }
    for frame in &source.statements {
        for row in &frame.rows {
            let line = line(row, &ids, fold)?;
            fold.add_line(line)?;
        }
    }
    Ok(ids)
}

pub(super) fn line(row: &Row, ids: &[TermId], fold: &mut RdfFold) -> Result<Line, Failure> {
    use Row::{Annotation, Quad, Reifies};
    let graph_id = |graph: Option<usize>| graph.map(|id| mapped(ids, id)).transpose();
    Ok(match *row {
        Quad { terms, graph } => Line::Quad(map_triple(ids, terms)?, graph_id(graph)?),
        Reifies {
            reifier,
            triple,
            graph,
        } => {
            let triple = fold.intern_term(Term::Triple(map_triple(ids, triple)?))?;
            Line::ReifierBinding([mapped(ids, reifier)?, triple], graph_id(graph)?)
        }
        Annotation { terms, graph } => {
            Line::Annotation(map_triple(ids, terms)?, NonZeroU64::MIN, graph_id(graph)?)
        }
    })
}

pub(super) fn mapped(ids: &[TermId], id: usize) -> Result<TermId, Failure> {
    ids.get(id).copied().ok_or(Failure::MissingSourceTerm(id))
}

fn map_triple(ids: &[TermId], [s, p, o]: [usize; 3]) -> Result<[TermId; 3], Failure> {
    Ok([mapped(ids, s)?, mapped(ids, p)?, mapped(ids, o)?])
}

fn blank_label(label: &Blank) -> Result<Vec<u8>, FoldError> {
    // The tag separates anonymous entries from any authored byte label.
    // The canonical writer allocates the resulting file's actual labels.
    let (tag, bytes) = match label {
        Blank::Named(bytes) => (1, bytes.as_slice()),
        Blank::Anonymous(id) => {
            let mut bytes = Vec::new();
            bytes.try_reserve_exact(9)?;
            bytes.push(0);
            bytes.extend_from_slice(&(*id as u64).to_be_bytes());
            return Ok(bytes);
        }
    };
    let mut label = Vec::new();
    label.try_reserve_exact(bytes.len() + 1)?;
    label.push(tag);
    label.extend_from_slice(bytes);
    Ok(label)
}

impl thin_rust_error::StructuredError for Failure {
    thin_rust_error::error_visit! {
        Fold(cause) => "conversion-map-rdf-fold" { "cause" => Cause(cause) },
        MissingSourceTerm(id) => "conversion-map-rdf-missing-source-term" {
            "id" => Unsigned(*id as u128),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reader::conversion::{SOURCE_LIMITS, rdf_fold::RdfKind, rows::Kind};
    use purrdf_lex::cbor::StructuralItem;

    #[test]
    fn result_joins_annotation_counts_and_interns_reified_triples_without_joining_blank_scopes() {
        let item = |bytes| StructuralItem::parse(bytes, SOURCE_LIMITS).unwrap();
        let dictionary = b"\x84\xa2\x61k\x00\x61v\x61s\xa2\x61k\x00\x61v\x61p\xa2\x61k\x01\x61v\x60\xa2\x61k\x02\x61v\x61b";
        let annotation = b"\x82\x83\x00\x01\x02\x83\x00\x01\x02";
        let later = b"\x81\x83\x00\x01\x02";
        let reifies = b"\x81\x84\x03\x00\x01\x02";
        let mut fold = RdfFold::default();
        let mut reifiers = Vec::new();
        for (offset, annotations) in [(10, annotation.as_slice()), (100, later.as_slice())] {
            let mut source = SourceRdf::new(offset);
            source
                .fold(RdfKind::Terms, item(dictionary), offset + 1)
                .unwrap();
            source
                .fold(
                    RdfKind::Rows(Kind::Annotation),
                    item(annotations),
                    offset + 2,
                )
                .unwrap();
            source
                .fold(RdfKind::Rows(Kind::Reifies), item(reifies), offset + 3)
                .unwrap();
            let ids = segment(&source, &mut fold).unwrap();
            assert!(matches!(
                fold.term(ids[2]),
                Some(Term::Typed { lexical, datatype })
                    if lexical.is_empty()
                        && matches!(fold.term(*datatype), Some(Term::Iri(iri)) if iri == purrdf_xsd::datatype::XSD_STRING),
            ));
            reifiers.push(ids[3]);
        }
        assert_ne!(reifiers[0], reifiers[1]);
        let lines: Vec<_> = fold.lines().collect();
        assert!(matches!(
            lines.as_slice(),
            [Line::Annotation(_, count, None), Line::ReifierBinding([first, target], None), Line::ReifierBinding([second, same_target], None)]
                if count.get() == 3 && *first == reifiers[0] && *second == reifiers[1] && target == same_target,
        ));
    }
}
