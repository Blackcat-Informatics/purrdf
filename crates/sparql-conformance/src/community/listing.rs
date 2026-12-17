// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Listings of a produced report or result bag that do not depend on the blank
//! labels a producer minted or the order it answered in, so the digest of a
//! difference is the same on every run of the same engine.
//!
//! Every term is spelled by `purrdf_core::write_term_value` after its blank labels,
//! those nested in triple terms included, are renamed.

use std::collections::{BTreeMap, BTreeSet};

use purrdf_conformance_kit::report::{BlankCorrespondence, SourceRole};
use purrdf_core::{RdfDataset, TermBox, TermId, TermValue};
use purrdf_iri::vocab::sh;

use super::normalize_blank_labels;

/// Blank nodes numbered by first occurrence.
#[derive(Default)]
struct Blanks(BTreeMap<String, usize>);

impl Blanks {
    fn label(&mut self, label: &str) -> String {
        let next = self.0.len() + 1;
        format!("b{}", *self.0.entry(label.to_owned()).or_insert(next))
    }
}

/// A term in its canonical form with every blank label replaced by `rename`.
/// A literal's text that quotes a blank label, as an engine message can, has that
/// label normalized.
fn spell(term: &TermValue, rename: &mut dyn FnMut(&str) -> String) -> String {
    let renamed = term.fold(
        |leaf| match leaf {
            TermValue::Blank { label, .. } => TermValue::blank(rename(label)),
            TermValue::Literal {
                lexical_form,
                datatype,
                language,
                direction,
            } => TermValue::Literal {
                lexical_form: normalize_blank_labels(lexical_form),
                datatype: datatype.clone(),
                language: language.clone(),
                direction: *direction,
            },
            other => other.clone(),
        },
        |s, p, o| TermValue::Triple {
            s: TermBox::new(s),
            p: TermBox::new(p),
            o: TermBox::new(o),
        },
    );
    let mut out = String::new();
    purrdf_core::write_term_value(&renamed, &mut out);
    out
}

/// A term with every blank node hidden.
fn hidden(term: &TermValue) -> String {
    spell(term, &mut |_| "x".to_owned())
}

/// The rows of a produced result bag, one per line, with blank nodes numbered by
/// first occurrence. An unordered bag is sorted by its blank-free spelling, then by
/// the row's spelling with its own blank nodes numbered within the row, so the
/// listing does not depend on the order the engine answered in.
pub(super) fn rows_listing(
    variables: &[String],
    rows: &[Vec<Option<TermValue>>],
    ordered: bool,
) -> String {
    let spell_row = |row: &[Option<TermValue>], rename: &mut dyn FnMut(&str) -> String| {
        variables
            .iter()
            .zip(row)
            .map(|(variable, value)| {
                value.as_ref().map_or_else(
                    || format!("?{variable}=-"),
                    |value| format!("?{variable}={}", spell(value, rename)),
                )
            })
            .collect::<Vec<_>>()
            .join(" ")
    };
    let mut keyed: Vec<(String, String, &[Option<TermValue>])> = rows
        .iter()
        .map(|row| {
            let mut own = Blanks::default();
            (
                spell_row(row, &mut |_| "x".to_owned()),
                spell_row(row, &mut |label| own.label(label)),
                row.as_slice(),
            )
        })
        .collect();
    if !ordered {
        keyed.sort_by(|left, right| (&left.0, &left.1).cmp(&(&right.0, &right.1)));
    }
    let mut blanks = Blanks::default();
    keyed
        .iter()
        .map(|(_, _, row)| spell_row(row, &mut |label| blanks.label(label)))
        .collect::<Vec<_>>()
        .join("\n")
}

/// What a source blank node is, by its blank-free neighbours: the predicate and
/// object of each triple it starts and the subject and predicate of each triple
/// that reaches it from a named node.
fn describe_source(dataset: &RdfDataset, label: &str) -> String {
    let is = |id: TermId| matches!(dataset.term_value(id), TermValue::Blank { label: found, .. } if found == label);
    let mut parts = Vec::new();
    for quad in dataset.quads() {
        if is(quad.s) && !dataset.term_value(quad.o).is_blank() {
            parts.push(format!(
                "has {} {}",
                hidden(&dataset.term_value(quad.p)),
                hidden(&dataset.term_value(quad.o))
            ));
        }
        if is(quad.o) && !dataset.term_value(quad.s).is_blank() {
            parts.push(format!(
                "reached from {} by {}",
                hidden(&dataset.term_value(quad.s)),
                hidden(&dataset.term_value(quad.p))
            ));
        }
    }
    parts.sort();
    parts.join("; ")
}

/// A report as comparable lines: the triples of each result under the result's
/// position, every blank node numbered by first occurrence, and each blank-node
/// link to a source with what that source node is.
///
/// Subjects are ordered by their triples with blank nodes hidden, a linked blank
/// node shown as the source node it stands for, then by their triples with blank
/// nodes numbered within the subject alone.
pub(super) fn report_listing(
    report: &RdfDataset,
    links: &[BlankCorrespondence],
    data: &RdfDataset,
    shapes: &RdfDataset,
) -> Vec<String> {
    let linked: BTreeMap<&str, String> = links
        .iter()
        .map(|link| {
            let (role, source) = match link.source_role {
                SourceRole::DataGraph => ("data", describe_source(data, &link.source.label)),
                SourceRole::ShapesGraph => ("shapes", describe_source(shapes, &link.source.label)),
            };
            (
                link.report.label.as_str(),
                format!("the {role} node that {source}"),
            )
        })
        .collect();
    let anonymous = |term: TermId| match report.term_value(term) {
        TermValue::Blank { label, .. } if linked.contains_key(label.as_str()) => {
            format!("_:x[{}]", linked[label.as_str()])
        }
        value => hidden(&value),
    };
    let mut by_subject: BTreeMap<TermId, Vec<(String, TermId, TermId)>> = BTreeMap::new();
    let mut results = BTreeSet::new();
    for quad in report.quads() {
        if matches!(report.term_value(quad.p), TermValue::Iri(iri) if iri == sh::RESULT) {
            results.insert(quad.o);
        }
        by_subject.entry(quad.s).or_default().push((
            format!("{} {}", anonymous(quad.p), anonymous(quad.o)),
            quad.p,
            quad.o,
        ));
    }
    let mut ordered: Vec<(bool, String, String, TermId)> = by_subject
        .iter_mut()
        .map(|(subject, triples)| {
            triples.sort_by(|left, right| left.0.cmp(&right.0));
            let key = std::iter::once(anonymous(*subject))
                .chain(triples.iter().map(|triple| triple.0.clone()))
                .collect::<Vec<_>>()
                .join("\n");
            let mut own = Blanks::default();
            let mut rename = |label: &str| own.label(label);
            let local = std::iter::once(spell(&report.term_value(*subject), &mut rename))
                .chain(triples.iter().map(|(_, predicate, object)| {
                    format!(
                        "{} {}",
                        spell(&report.term_value(*predicate), &mut rename),
                        spell(&report.term_value(*object), &mut rename)
                    )
                }))
                .collect::<Vec<_>>()
                .join("\n");
            (results.contains(subject), key, local, *subject)
        })
        .collect();
    ordered.sort_by(|left, right| (left.0, &left.1, &left.2).cmp(&(right.0, &right.1, &right.2)));
    let mut blanks = Blanks::default();
    // Number every blank subject in subject order first, so a result's number
    // follows its position and not the order its subject was first quoted.
    for (_, _, _, subject) in &ordered {
        if let TermValue::Blank { label, .. } = report.term_value(*subject) {
            blanks.label(&label);
        }
    }
    let mut lines = Vec::new();
    let mut position = 0;
    for (is_result, _, _, subject) in &ordered {
        let owner = if *is_result {
            position += 1;
            format!("result {}", position - 1)
        } else {
            spell(&report.term_value(*subject), &mut |label| {
                blanks.label(label)
            })
        };
        for (_, predicate, object) in &by_subject[subject] {
            lines.push(format!(
                "{owner}: {} {}",
                hidden(&report.term_value(*predicate)),
                spell(&report.term_value(*object), &mut |label| blanks
                    .label(label))
            ));
        }
    }
    for link in links {
        lines.push(format!(
            "link _:{} is {}",
            blanks.label(&link.report.label),
            linked[link.report.label.as_str()]
        ));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::{report_listing, rows_listing};
    use purrdf_core::TermValue;

    fn listing(report: &str) -> Vec<String> {
        let parse = |text: &str| {
            purrdf::parse_dataset(text.as_bytes(), "application/n-triples", None)
                .expect("n-triples")
        };
        let empty = parse("");
        report_listing(&parse(report), &[], &empty, &empty)
    }

    const RESULT: &str = "<http://www.w3.org/ns/shacl#result>";
    const MESSAGE: &str = "<http://www.w3.org/ns/shacl#resultMessage>";
    const VALUE: &str = "<http://www.w3.org/ns/shacl#value>";

    /// Two reports that differ only in a literal's base direction list differently,
    /// and relabelling the producer's blank nodes changes nothing.
    #[test]
    fn a_base_direction_is_a_difference_and_blank_labels_are_not() {
        let report = |root: &str, result: &str, message: &str| {
            listing(&format!(
                "_:{root} {RESULT} _:{result} .\n_:{result} {MESSAGE} {message} .\n"
            ))
        };
        let rtl = report("r", "x", "\"m\"@en--rtl");
        assert_ne!(rtl, report("r", "x", "\"m\"@en"));
        assert_eq!(rtl, report("q", "y", "\"m\"@en--rtl"));
    }

    /// A blank node inside a triple term is part of the listing under its number,
    /// not under the producer's label.
    #[test]
    fn a_blank_node_in_a_triple_term_is_numbered() {
        let report = |subject: &str| {
            listing(&format!(
                "_:r {RESULT} _:x .\n_:x {VALUE} <<( {subject} <http://example.org/p> <http://example.org/o> )>> .\n"
            ))
        };
        let blank = report("_:s");
        assert_ne!(blank, report("<http://example.org/s>"));
        assert_eq!(blank, report("_:another"));
        assert!(
            blank.iter().any(|line| line.contains("<<( _:b")),
            "{blank:?}"
        );
    }

    /// Rows that differ only in which blank nodes they share list differently; rows
    /// that differ only in the producer's labels or order list the same.
    #[test]
    fn rows_differ_by_shared_blank_nodes_not_by_labels() {
        let variables = ["a".to_owned(), "b".to_owned()];
        let rows = |pairs: &[(&str, &str)]| {
            pairs
                .iter()
                .map(|(a, b)| vec![Some(TermValue::blank(*a)), Some(TermValue::blank(*b))])
                .collect::<Vec<_>>()
        };
        let shared = rows_listing(&variables, &rows(&[("p", "p"), ("q", "r")]), false);
        assert_eq!(
            shared,
            rows_listing(&variables, &rows(&[("s", "t"), ("u", "u")]), false)
        );
        assert_ne!(
            shared,
            rows_listing(&variables, &rows(&[("p", "q"), ("r", "s")]), false)
        );
    }
}
