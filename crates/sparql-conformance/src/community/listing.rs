// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Listings of a produced report or result bag that do not depend on the blank
//! labels a producer minted or the order it answered in.
//!
//! A result bag is listed as the canonical N-Quads of the encoding its comparison
//! uses ([`crate::compare::canonical_solutions`]). A report is ordered by its
//! canonical blank labels ([`purrdf_core::try_canonicalize`]) and its terms are
//! spelled by `purrdf_core::write_term_value` after their blank labels, those
//! nested in triple terms included, are renamed. Every blank node of the report,
//! including one that occurs only inside a triple term, receives a canonical
//! label, and a node the canonicalization does not label is an error. Canonical
//! labels are isomorphism-invariant, so two reports that differ only in blank
//! labels or order list identically; the tests name the cases proved.

use std::collections::{BTreeMap, BTreeSet};

use purrdf_conformance_kit::GradeError;
use purrdf_conformance_kit::report::{BlankCorrespondence, SourceRole};
use purrdf_core::{RdfDataset, RdfDatasetBuilder, TermBox, TermFactory, TermId, TermValue};
use purrdf_iri::vocab::{rdf, sh};

/// Blank nodes numbered by first occurrence.
#[derive(Default)]
struct Blanks(BTreeMap<String, usize>);

impl Blanks {
    fn label(&mut self, label: &str) -> String {
        let next = self.0.len() + 1;
        format!("b{}", *self.0.entry(label.to_owned()).or_insert(next))
    }
}

/// `text` with each `_:<label>` replaced by `_:` and `rename(label)` when `label`
/// is a blank node of the dataset the term came from (`known`). Any other text,
/// including `_:` that names no blank node there, is kept exactly as written.
fn rename_quoted(
    text: &str,
    known: &dyn Fn(&str) -> bool,
    rename: &mut dyn FnMut(&str) -> String,
) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("_:") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let end = after
            .find(|c: char| !c.is_ascii_alphanumeric())
            .unwrap_or(after.len());
        let label = &after[..end];
        out.push_str("_:");
        if !label.is_empty() && known(label) {
            out.push_str(&rename(label));
        } else {
            out.push_str(label);
        }
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

/// A term in its canonical form with every blank label replaced by `rename`.
/// A literal's lexical form is kept as written, except that a quoted label of a
/// blank node of the term's own dataset (`known`), which a producer minted at
/// random, is renamed like the blank node it names.
fn spell(
    term: &TermValue,
    known: &dyn Fn(&str) -> bool,
    rename: &mut dyn FnMut(&str) -> String,
) -> String {
    let rename = std::cell::RefCell::new(rename);
    let renamed = term.fold(
        |leaf| match leaf {
            TermValue::Blank { label, .. } => TermValue::blank((rename.borrow_mut())(label)),
            TermValue::Literal {
                lexical_form,
                datatype,
                language,
                direction,
            } => TermValue::Literal {
                lexical_form: rename_quoted(lexical_form, known, &mut |label| {
                    (rename.borrow_mut())(label)
                }),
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
fn hidden(term: &TermValue, known: &dyn Fn(&str) -> bool) -> String {
    spell(term, known, &mut |_| "x".to_owned())
}

/// The rows of a produced result bag as the canonical N-Quads of the encoding
/// its comparison uses: one blank node per row and one quad per bound cell, plus
/// the row position when `ordered`.
///
/// # Errors
/// Returns the encoding's refusal of a malformed bag or a canonicalization limit.
pub(super) fn rows_listing(
    variables: &[String],
    rows: &[Vec<Option<TermValue>>],
    ordered: bool,
    control: &mut purrdf_core::CanonicalizationControl<'_>,
) -> Result<String, crate::compare::CompareError> {
    Ok(
        crate::compare::canonical_solutions(variables, rows, ordered, control)?
            .nquads()
            .to_owned(),
    )
}

/// What a source blank node is: its canonical label in its source graph, which
/// separates nodes that differ only in how they reach other blank nodes, then its
/// blank-free neighbours for a reader: the predicate and object of each triple it
/// starts and the subject and predicate of each triple that reaches it from a
/// named node.
fn describe_source(
    dataset: &RdfDataset,
    label: &str,
    canonical: &BTreeMap<String, String>,
) -> String {
    let is = |id: TermId| matches!(dataset.term_value(id), TermValue::Blank { label: found, .. } if found == label);
    let known = |quoted: &str| canonical.contains_key(quoted);
    let mut parts = Vec::new();
    if let Some(label) = canonical.get(label) {
        parts.push(format!("is canonically {label}"));
    }
    for quad in dataset.quads() {
        if is(quad.s) && !dataset.term_value(quad.o).is_blank() {
            parts.push(format!(
                "has {} {}",
                hidden(&dataset.term_value(quad.p), &known),
                hidden(&dataset.term_value(quad.o), &known)
            ));
        }
        if is(quad.o) && !dataset.term_value(quad.s).is_blank() {
            parts.push(format!(
                "reached from {} by {}",
                hidden(&dataset.term_value(quad.s), &known),
                hidden(&dataset.term_value(quad.p), &known)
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
/// node shown as the source node it stands for, then by the canonical label of the
/// subject in the report with each link attached to its blank node. Two subjects
/// that still tie have the same canonical label, so they are indistinguishable to it.
///
/// # Errors
/// Returns a storage refusal or a canonicalization limit.
pub(super) fn report_listing(
    report: &RdfDataset,
    links: &[BlankCorrespondence],
    data: &RdfDataset,
    shapes: &RdfDataset,
    control: &mut purrdf_core::CanonicalizationControl<'_>,
) -> Result<Vec<String>, GradeError> {
    let none = BTreeMap::new();
    let data_labels = canonical_labels(data, &none, control)?;
    let shapes_labels = canonical_labels(shapes, &none, control)?;
    let linked: BTreeMap<&str, String> = links
        .iter()
        .map(|link| {
            let (role, source) = match link.source_role {
                SourceRole::DataGraph => (
                    "data",
                    describe_source(data, &link.source.label, &data_labels),
                ),
                SourceRole::ShapesGraph => (
                    "shapes",
                    describe_source(shapes, &link.source.label, &shapes_labels),
                ),
            };
            (
                link.report.label.as_str(),
                format!("the {role} node that {source}"),
            )
        })
        .collect();
    let canonical_labels = canonical_labels(report, &linked, control)?;
    // Every blank node of the report, so a label quoted in a literal is told from
    // text that merely begins with `_:`.
    let known = |quoted: &str| canonical_labels.contains_key(quoted);
    let anonymous = |term: TermId| match report.term_value(term) {
        TermValue::Blank { label, .. } if linked.contains_key(label.as_str()) => {
            format!("_:x[{}]", linked[label.as_str()])
        }
        value => hidden(&value, &known),
    };
    // A blank node without a canonical label is recorded here and refused below,
    // once the lookup returns; the label it was spelled with is never used.
    let unlabelled = std::cell::RefCell::new(None::<String>);
    let canonical = |term: TermId| {
        spell(&report.term_value(term), &known, &mut |label| {
            canonical_labels.get(label).cloned().unwrap_or_else(|| {
                unlabelled
                    .borrow_mut()
                    .get_or_insert_with(|| label.to_owned());
                label.to_owned()
            })
        })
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
            triples.sort_by_cached_key(|(key, predicate, object)| {
                (key.clone(), canonical(*predicate), canonical(*object))
            });
            let key = std::iter::once(anonymous(*subject))
                .chain(triples.iter().map(|triple| triple.0.clone()))
                .collect::<Vec<_>>()
                .join("\n");
            let local = canonical(*subject);
            (results.contains(subject), key, local, *subject)
        })
        .collect();
    ordered.sort_by(|left, right| (left.0, &left.1, &left.2).cmp(&(right.0, &right.1, &right.2)));
    if let Some(label) = unlabelled.into_inner() {
        return Err(GradeError::Malformed(format!(
            "the canonicalization issued no label for the report's blank node {label}"
        )));
    }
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
            spell(&report.term_value(*subject), &known, &mut |label| {
                blanks.label(label)
            })
        };
        for (_, predicate, object) in &by_subject[subject] {
            lines.push(format!(
                "{owner}: {} {}",
                hidden(&report.term_value(*predicate), &known),
                spell(&report.term_value(*object), &known, &mut |label| blanks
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
    Ok(lines)
}

/// The canonical label of every blank node of `report`, by its label in `report`,
/// computed over the report with each linked blank node given an `rdf:value` of
/// what it stands for, so nodes that differ only in their links are told apart.
fn canonical_labels(
    report: &RdfDataset,
    linked: &BTreeMap<&str, String>,
    control: &mut purrdf_core::CanonicalizationControl<'_>,
) -> Result<BTreeMap<String, String>, GradeError> {
    let mut builder = RdfDatasetBuilder::new();
    let mut blanks = BTreeMap::new();
    let mut intern = |builder: &mut RdfDatasetBuilder, id: TermId| {
        let value = report.term_value(id);
        let interned = TermFactory::intern_value(builder, &value)?;
        // Every blank node of the term, those inside triple terms included.
        let mut identities = Vec::new();
        let _ = value.visit_blank_identities(|label, scope| {
            identities.push((label.to_owned(), scope));
            std::ops::ControlFlow::<()>::Continue(())
        });
        for (label, scope) in identities {
            let node = builder.intern_blank(&label, scope)?;
            blanks.insert(label, node);
        }
        Ok::<_, GradeError>(interned)
    };
    for quad in report.quads() {
        let (s, p, o) = (
            intern(&mut builder, quad.s)?,
            intern(&mut builder, quad.p)?,
            intern(&mut builder, quad.o)?,
        );
        builder.push_quad(s, p, o, None)?;
    }
    let value = builder.intern_iri(rdf::VALUE)?;
    for (label, what) in linked {
        if let Some(&node) = blanks.get(*label) {
            let what =
                TermFactory::intern_value(&mut builder, &TermValue::simple_literal(what.as_str()))?;
            builder.push_quad(node, value, what, None)?;
        }
    }
    let dataset = builder.freeze()?;
    let canonical =
        purrdf_core::try_canonicalize(&dataset, control).map_err(GradeError::Canonicalization)?;
    blanks
        .into_iter()
        .map(|(label, id)| {
            canonical
                .label(&id)
                .map(|text| (label.clone(), text.to_owned()))
                .ok_or_else(|| {
                    GradeError::Malformed(format!(
                        "the canonicalization issued no label for the report's blank node {label}"
                    ))
                })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{report_listing, rows_listing};
    use purrdf_core::TermValue;

    fn control() -> purrdf_core::CanonicalizationControl<'static> {
        purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None)
    }

    fn listing(report: &str) -> Vec<String> {
        let parse = |text: &str| {
            purrdf::parse_dataset(text.as_bytes(), "application/n-triples", None)
                .expect("n-triples")
        };
        let empty = parse("");
        report_listing(&parse(report), &[], &empty, &empty, &mut control()).expect("listing")
    }

    const RESULT: &str = "<http://www.w3.org/ns/shacl#result>";
    const MESSAGE: &str = "<http://www.w3.org/ns/shacl#resultMessage>";
    const VALUE: &str = "<http://www.w3.org/ns/shacl#value>";
    const DETAIL: &str = "<http://www.w3.org/ns/shacl#detail>";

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

    /// Results that tie on everything but how they share a nested blank node list
    /// the same whatever order the producer wrote them in.
    #[test]
    fn tied_results_list_the_same_in_any_order() {
        let results = [
            format!("_:r {RESULT} _:a .\n_:a {DETAIL} _:p .\n"),
            format!("_:r {RESULT} _:b .\n_:b {DETAIL} _:q .\n"),
            format!("_:r {RESULT} _:c .\n_:c {DETAIL} _:p .\n"),
        ];
        let forward = listing(&results.concat());
        let backward = listing(
            &[&results[2], &results[0], &results[1]]
                .map(String::as_str)
                .concat(),
        );
        assert_eq!(forward, backward);
        let unshared = listing(&format!(
            "{}{}_:r {RESULT} _:c .\n_:c {DETAIL} _:s .\n",
            results[0], results[1]
        ));
        assert_ne!(forward, unshared);
    }

    /// A blank node that occurs only inside triple terms is labelled canonically:
    /// the same report written in two orders lists identically, and a report
    /// whose nested blank node is not shared across results does not.
    #[test]
    fn a_blank_node_only_inside_triple_terms_lists_the_same_in_any_order() {
        let a = format!(
            "_:a <http://www.w3.org/ns/shacl#focusNode> <http://example.org/1> .\n\
             _:a {VALUE} <<( _:s <http://example.org/p> <http://example.org/o> )>> .\n\
             _:a {VALUE} <<( _:t <http://example.org/p> <http://example.org/o> )>> .\n"
        );
        let a_reversed = format!(
            "_:a <http://www.w3.org/ns/shacl#focusNode> <http://example.org/1> .\n\
             _:a {VALUE} <<( _:t <http://example.org/p> <http://example.org/o> )>> .\n\
             _:a {VALUE} <<( _:s <http://example.org/p> <http://example.org/o> )>> .\n"
        );
        let b = |nested: &str| {
            format!(
                "_:b <http://www.w3.org/ns/shacl#focusNode> <http://example.org/2> .\n\
                 _:b {VALUE} <<( _:{nested} <http://example.org/p> <http://example.org/o> )>> .\n"
            )
        };
        let root = format!("_:r {RESULT} _:a .\n_:r {RESULT} _:b .\n");
        let shared = listing(&format!("{root}{a}{}", b("s")));
        assert_eq!(shared, listing(&format!("{root}{a_reversed}{}", b("s"))));
        assert_eq!(shared, listing(&format!("{}{}{a}", b("s"), root)));
        let unshared = listing(&format!("{root}{a}{}", b("u")));
        assert_ne!(shared, unshared);
    }

    /// A bag lists the same whatever order its rows arrive in and whatever labels
    /// they carry; a bag whose rows share blank nodes differently does not.
    #[test]
    fn rows_differ_by_shared_blank_nodes_not_by_order_or_labels() {
        let one = ["v".to_owned()];
        let bag = |labels: &[&str]| {
            let rows: Vec<_> = labels
                .iter()
                .map(|label| vec![Some(TermValue::blank(*label))])
                .collect();
            rows_listing(&one, &rows, false, &mut control()).expect("listing")
        };
        assert_eq!(bag(&["p", "q", "p"]), bag(&["p", "p", "q"]));
        assert_eq!(bag(&["p", "q", "p"]), bag(&["s", "s", "t"]));
        assert_ne!(bag(&["p", "q", "p"]), bag(&["p", "q", "r"]));

        let two = ["a".to_owned(), "b".to_owned()];
        let pairs = |pairs: &[(&str, &str)]| {
            let rows: Vec<_> = pairs
                .iter()
                .map(|(a, b)| vec![Some(TermValue::blank(*a)), Some(TermValue::blank(*b))])
                .collect();
            rows_listing(&two, &rows, false, &mut control()).expect("listing")
        };
        assert_ne!(
            pairs(&[("p", "p"), ("q", "r")]),
            pairs(&[("p", "q"), ("r", "s")])
        );
    }

    /// A literal that quotes `_:` text naming no blank node of the report keeps
    /// that text: two reports whose literals differ only there are different.
    #[test]
    fn a_literal_quoting_no_blank_node_is_listed_as_written() {
        let report = |text: &str| {
            listing(&format!(
                "_:r {RESULT} _:x .\n_:x {MESSAGE} \"reference _:{text}\" .\n"
            ))
        };
        assert_ne!(report("original"), report("other"));
        assert!(
            report("original")
                .iter()
                .any(|line| line.contains("reference _:original")),
        );
    }

    /// A literal that quotes the label of a blank node of the report is listed
    /// with that node's canonical name, so two runs of one engine that mint
    /// different random labels list identically.
    #[test]
    fn a_literal_quoting_a_report_blank_label_is_listed_canonically() {
        let report = |label: &str| {
            listing(&format!(
                "_:r {RESULT} _:{label} .\n_:{label} {MESSAGE} \"returns _:{label}\" .\n"
            ))
        };
        let (first, second) = (report("Baaaa1"), report("Czzzz9"));
        assert_eq!(first, second);
        assert!(
            first
                .iter()
                .all(|line| !line.contains("Baaaa1") && !line.contains("Czzzz9")),
            "{first:?}"
        );
    }

    /// Two source blank nodes with the same blank-free neighbours but different
    /// blank structure are different link targets.
    #[test]
    fn links_to_structurally_different_source_nodes_list_differently() {
        use purrdf_conformance_kit::report::{BlankCorrespondence, SourceRole};
        let parse = |text: &str| {
            purrdf::parse_dataset(text.as_bytes(), "application/n-triples", None)
                .expect("n-triples")
        };
        let data = parse(
            "<http://example.org/a> <http://example.org/p> _:n1 .\n\
             <http://example.org/a> <http://example.org/p> _:n2 .\n\
             _:n1 <http://example.org/q> _:m1 .\n_:m1 <http://example.org/r> \"x\" .\n\
             _:n2 <http://example.org/q> _:m2 .\n_:m2 <http://example.org/r> \"y\" .\n",
        );
        let report = parse(&format!(
            "_:r {RESULT} _:x .\n_:x <http://www.w3.org/ns/shacl#focusNode> _:f .\n"
        ));
        let empty = parse("");
        let (emitted, sources) = (
            super::super::blank_labels(&report),
            super::super::blank_labels(&data),
        );
        let to = |source: &str| {
            let links = [BlankCorrespondence {
                report: emitted["f"].clone(),
                source_role: SourceRole::DataGraph,
                source: sources[source].clone(),
            }];
            report_listing(&report, &links, &data, &empty, &mut control()).expect("listing")
        };
        assert_ne!(to("n1"), to("n2"));
        assert_eq!(to("n1"), to("n1"));
    }
}
