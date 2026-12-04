// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Source row occurrences and segment-local reference resolution.

use purrdf_lex::cbor::{DecodeError, StructuralItem};

use super::terms::{Failure, Finding, SourceTerm, TermView, number, prior_id};
use crate::reader_rows::TermIdBase;

#[derive(Clone, Copy)]
pub(super) enum Kind {
    Quad,
    Reifies,
    Annotation,
}

#[derive(Debug, PartialEq, Eq, Hash)]
pub(super) enum Row {
    Quad {
        terms: [usize; 3],
        graph: Option<usize>,
    },
    Reifies {
        reifier: usize,
        triple: [usize; 3],
        graph: Option<usize>,
    },
    Annotation {
        terms: [usize; 3],
        graph: Option<usize>,
    },
}

/// Keep every admitted occurrence. A repeated annotation contributes another
/// count, and a frame-target directive needs the rows of the exact occurrence.
#[cfg(test)]
pub(super) fn read<'a, 'terms>(
    rows: impl Iterator<Item = Result<StructuralItem<'a>, DecodeError>>,
    kind: Kind,
    terms: impl Into<TermView<'terms>>,
    base: TermIdBase,
) -> Result<Vec<Row>, Failure> {
    let (output, finding) = scan(rows, kind, terms.into(), base, true, |_, _| Ok(()))?;
    finding.map_or(Ok(output), |issue| Err(issue.into()))
}

pub(super) fn scan<'a>(
    rows: impl Iterator<Item = Result<StructuralItem<'a>, DecodeError>>,
    kind: Kind,
    terms: TermView<'_>,
    base: TermIdBase,
    collect: bool,
    mut observe: impl FnMut(&Row, TermView<'_>) -> Result<(), Failure>,
) -> Result<(Vec<Row>, Option<Finding>), Failure> {
    let mut output = Vec::new();
    let mut finding: Option<Finding> = None;
    for item in rows {
        match inspect_row(item?, kind, terms, base, |row| observe(row, terms)) {
            Ok(row) => {
                if collect && finding.is_none() {
                    output.try_reserve(1)?;
                    output.push(row);
                }
            }
            Err(Failure::Semantic(issue)) => {
                finding = Some(finding.map_or(issue, |first| first.min(issue)));
            }
            Err(error) => return Err(error),
        }
    }
    Ok((output, finding))
}

pub(super) fn read_row(
    item: StructuralItem<'_>,
    kind: Kind,
    terms: TermView<'_>,
    base: TermIdBase,
) -> Result<Row, Failure> {
    inspect_row(item, kind, terms, base, |_| Ok(()))
}

fn inspect_row(
    item: StructuralItem<'_>,
    kind: Kind,
    terms: TermView<'_>,
    base: TermIdBase,
    observe: impl FnOnce(&Row) -> Result<(), Failure>,
) -> Result<Row, Failure> {
    let mut values = item.array().ok_or(Finding::RowShape)?;
    let required = if matches!(kind, Kind::Reifies) { 4 } else { 3 };
    let mut ids = [None; 5];
    let mut width = 0;
    let mut malformed = false;
    for id in &mut ids[..=required] {
        let Some(value) = values.next().transpose()? else {
            break;
        };
        width += 1;
        let Some(raw) = number(value)? else {
            malformed = true;
            continue;
        };
        *id = Some(prior_id(raw, base, terms.len()).ok_or(Finding::Reference)?);
    }
    let resolved = |slot: usize| ids[slot].and_then(|id| terms.get(id));
    let predicate = required - 2;
    let position = (0..=required).any(|slot| {
        resolved(slot).is_some_and(|term| match slot {
            slot if slot == predicate => !matches!(term, SourceTerm::Iri(_)),
            slot if slot == required - 1 => false,
            _ => !term.is_resource(),
        })
    });
    let row = if !malformed && width >= required && values.next().transpose()?.is_none() {
        row_from_ids(kind, ids)
    } else {
        Err(Finding::RowShape.into())
    };
    // Layout observes complete S1 rows before P9 judges result positions.
    // In particular, S1 admits a quoted triple in quad subject position.
    if let Ok(row) = &row {
        observe(row)?;
    }
    if position {
        return Err(Finding::Position.into());
    }
    row
}

fn row_from_ids(kind: Kind, ids: [Option<usize>; 5]) -> Result<Row, Failure> {
    let [Some(a), Some(b), Some(c), d, e] = ids else {
        return Err(Finding::RowShape.into());
    };
    Ok(match kind {
        Kind::Quad => Row::Quad {
            terms: [a, b, c],
            graph: d,
        },
        Kind::Annotation => Row::Annotation {
            terms: [a, b, c],
            graph: d,
        },
        Kind::Reifies => Row::Reifies {
            reifier: a,
            triple: [b, c, d.ok_or(Finding::RowShape)?],
            graph: e,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reader::conversion::SOURCE_LIMITS;
    use crate::reader::conversion::terms::SourceTerms;

    fn array(bytes: &[u8]) -> impl Iterator<Item = Result<StructuralItem<'_>, DecodeError>> {
        StructuralItem::parse(bytes, SOURCE_LIMITS)
            .unwrap()
            .array()
            .unwrap()
    }

    #[test]
    fn snapshot_row_ids_are_relative_and_annotation_occurrences_are_not_deduplicated() {
        let mut terms = SourceTerms::default();
        let dictionary = b"\x83\xa1\x61k\x02\xa2\x61k\x00\x61v\x61p\xa2\x61k\x01\x61v\x61v";
        terms.append(array(dictionary), 20, 0, false).unwrap();
        terms.append(array(dictionary), 50, 50, true).unwrap();
        let annotated = b"\x82\x83\x00\x01\x02\x83\x00\x01\x02";
        assert_eq!(
            read(array(annotated), Kind::Annotation, &terms, TermIdBase(3)).unwrap(),
            [
                Row::Annotation {
                    terms: [3, 4, 5],
                    graph: None
                },
                Row::Annotation {
                    terms: [3, 4, 5],
                    graph: None
                }
            ],
        );
        let reified = b"\x81\x85\x00\x00\x01\x02\x00";
        assert_eq!(
            read(array(reified), Kind::Reifies, &terms, TermIdBase(3)).unwrap(),
            [Row::Reifies {
                reifier: 3,
                triple: [3, 4, 5],
                graph: Some(3)
            }],
        );
    }

    #[test]
    fn row_refusals_precede_or_follow_shape_as_their_rule_requires() {
        let mut terms = SourceTerms::default();
        let dictionary = b"\x83\xa1\x61k\x02\xa2\x61k\x00\x61v\x61p\xa2\x61k\x01\x61v\x61v";
        terms.append(array(dictionary), 20, 0, false).unwrap();
        let non_array_then_dangling = b"\x82\xf6\x83\x00\x01\x03";
        assert!(matches!(
            read(
                array(non_array_then_dangling),
                Kind::Quad,
                &terms,
                TermIdBase(0)
            ),
            Err(Failure::Semantic(Finding::Reference)),
        ));
        let malformed_object_and_literal_subject = b"\x81\x83\x02\x01\xf6";
        assert!(matches!(
            read(
                array(malformed_object_and_literal_subject),
                Kind::Quad,
                &terms,
                TermIdBase(0)
            ),
            Err(Failure::Semantic(Finding::Position)),
        ));
        assert_eq!(
            read(
                array(b"\x81\x83\x00\x01\x02"),
                Kind::Quad,
                &terms,
                TermIdBase(0)
            )
            .unwrap(),
            [Row::Quad {
                terms: [0, 1, 2],
                graph: None
            }],
        );
    }
}
