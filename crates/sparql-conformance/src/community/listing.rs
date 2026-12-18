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
use purrdf_lex::terminals;

/// Blank nodes numbered by first occurrence.
#[derive(Default)]
struct Blanks(BTreeMap<String, usize>);

impl Blanks {
    fn label(&mut self, label: &str) -> String {
        let next = self.0.len() + 1;
        format!("b{}", *self.0.entry(label.to_owned()).or_insert(next))
    }
}

/// One stretch of a literal's text, split at each `_:`.
enum Piece<'a> {
    /// Text kept as written.
    Text(&'a str),
    /// A `_:` that does not start the label of a known blank node.
    Plain,
    /// The complete label of a known blank node, written `_:<label>`.
    Quoted(&'a str),
}

/// The byte length of the longest blank node label that begins `after`, by the
/// `BLANK_NODE_LABEL` production: a `.` may occur inside a label but not end it.
fn label_len(after: &str) -> usize {
    let mut end = 0;
    for (index, c) in after.char_indices() {
        let allowed = if index == 0 {
            terminals::is_blank_node_label_start(c)
        } else {
            terminals::is_pn_chars(c) || c == '.'
        };
        if !allowed {
            break;
        }
        if c != '.' {
            end = index + c.len_utf8();
        }
    }
    end
}

/// `text` split at each `_:`. A label is quoted only when the complete label,
/// which a longer name sharing its prefix is not, is a blank node of the dataset
/// the term came from (`known`).
fn split_quoted<'a>(text: &'a str, known: &dyn Fn(&str) -> bool) -> Vec<Piece<'a>> {
    let mut pieces = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("_:") {
        if start > 0 {
            pieces.push(Piece::Text(&rest[..start]));
        }
        let after = &rest[start + 2..];
        let label = &after[..label_len(after)];
        if !label.is_empty() && known(label) {
            pieces.push(Piece::Quoted(label));
            rest = &after[label.len()..];
        } else {
            pieces.push(Piece::Plain);
            rest = after;
        }
    }
    if !rest.is_empty() {
        pieces.push(Piece::Text(rest));
    }
    pieces
}

/// `text` as an injective encoding that names each quoted blank node through
/// `rename`: a backslash is doubled, a `_:` that quotes no known blank node is
/// written `\_:`, and a quoted label is written `_:` and `rename(label)`. An
/// unescaped `_:` of the result therefore comes from a rename alone, so two texts
/// encode alike only when they are alike up to the renaming.
fn rename_quoted(
    text: &str,
    known: &dyn Fn(&str) -> bool,
    rename: &mut dyn FnMut(&str) -> String,
) -> String {
    let mut out = String::with_capacity(text.len());
    for piece in split_quoted(text, known) {
        match piece {
            Piece::Text(chunk) => out.push_str(&chunk.replace('\\', "\\\\")),
            Piece::Plain => out.push_str("\\_:"),
            Piece::Quoted(label) => {
                out.push_str("_:");
                out.push_str(&rename(label));
            }
        }
    }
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
    let labels = carrier_labels(report, links, data, shapes, control)?;
    let linked: BTreeMap<&str, String> = links
        .iter()
        .map(|link| {
            let (role, source) = match link.source_role {
                SourceRole::DataGraph => (
                    "data",
                    describe_source(data, &link.source.label, &labels.data),
                ),
                SourceRole::ShapesGraph => (
                    "shapes",
                    describe_source(shapes, &link.source.label, &labels.shapes),
                ),
            };
            (
                link.report.label.as_str(),
                format!("the {role} node that {source}"),
            )
        })
        .collect();
    let canonical_labels = labels.report;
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

/// The canonical label of every blank node of each graph a report lists, by its
/// label in that graph.
struct CarrierLabels {
    report: BTreeMap<String, String>,
    data: BTreeMap<String, String>,
    shapes: BTreeMap<String, String>,
}

/// One graph of the carrier: its blank labels are prefixed with `prefix` and its
/// quads are in the carrier graph named `graph`, so graphs never merge.
struct Part<'a> {
    dataset: &'a RdfDataset,
    prefix: &'static str,
    graph: &'static str,
}

/// A literal of the carrier that quotes blank nodes: the blank node standing for
/// it, the literal with the quoted labels removed, and the nodes it quoted in
/// order.
struct Holder {
    label: String,
    text: TermValue,
    quoted: Vec<String>,
}

const REPORT_GRAPH: &str = "urn:purrdf:carrier:report";
const DATA_GRAPH: &str = "urn:purrdf:carrier:data";
const SHAPES_GRAPH: &str = "urn:purrdf:carrier:shapes";
const DATA_LINK_GRAPH: &str = "urn:purrdf:carrier:data-link";
const SHAPES_LINK_GRAPH: &str = "urn:purrdf:carrier:shapes-link";

/// Every blank identity of `dataset`, those inside triple terms included.
fn blank_identities(dataset: &RdfDataset) -> BTreeMap<String, purrdf_core::BlankScope> {
    let mut found = BTreeMap::new();
    for quad in dataset.quads() {
        for id in [quad.s, quad.p, quad.o] {
            let _ = dataset
                .term_value(id)
                .visit_blank_identities(|label, scope| {
                    found.insert(label.to_owned(), scope);
                    std::ops::ControlFlow::<()>::Continue(())
                });
        }
    }
    found
}

/// The canonical labels of the report, the data graph and the shapes graph, each
/// by its label in its own graph, computed over one carrier that holds the three
/// graphs and the report's blank-node links to the other two.
///
/// A label is a function of the whole structure, so it is the same for any
/// relabelling or order of the producer's blank nodes, and nodes of a source
/// graph that only symmetry separates are told apart by the report's links alone.
/// A literal that quotes a blank node of its own graph, whether it is an object
/// or nested in a triple term, is replaced by a node that holds the literal with
/// the quoted labels removed and one `rdf:_N` edge to each quoted node, so the
/// quoted names themselves never reach the canonicalization as text.
fn carrier_labels(
    report: &RdfDataset,
    links: &[BlankCorrespondence],
    data: &RdfDataset,
    shapes: &RdfDataset,
    control: &mut purrdf_core::CanonicalizationControl<'_>,
) -> Result<CarrierLabels, GradeError> {
    let parts = [
        Part {
            dataset: report,
            prefix: "r",
            graph: REPORT_GRAPH,
        },
        Part {
            dataset: data,
            prefix: "d",
            graph: DATA_GRAPH,
        },
        Part {
            dataset: shapes,
            prefix: "s",
            graph: SHAPES_GRAPH,
        },
    ];
    let mut builder = RdfDatasetBuilder::new();
    let mut nodes: [BTreeMap<String, TermId>; 3] = Default::default();
    let member_prefix = rdf::MEMBER_PREFIX;
    let value = builder.intern_iri(rdf::VALUE)?;
    let synthetic = std::cell::Cell::new(0_usize);
    for (part, nodes) in parts.iter().zip(nodes.iter_mut()) {
        let graph = builder.intern_iri(part.graph)?;
        for (label, scope) in blank_identities(part.dataset) {
            let node = builder.intern_blank(&format!("{}_{label}", part.prefix), scope)?;
            nodes.insert(label, node);
        }
        let known = |quoted: &str| nodes.contains_key(quoted);
        // The literal's text in the injective encoding with every quoted label
        // dropped: a reference stays `_:` and a plain `_:` stays `\_:`, so the
        // text keeps where each reference stood and no producer label reaches it.
        let without_quotes = |text: &str| rename_quoted(text, &known, &mut |_| String::new());
        for quad in part.dataset.quads() {
            // A literal that quotes blank nodes, at any depth of a triple term,
            // stands in the carrier as a holder blank node.
            let pending = std::cell::RefCell::new(Vec::<Holder>::new());
            let carry = |term: &TermValue| {
                term.fold(
                    |leaf| match leaf {
                        TermValue::Blank { label, scope } => TermValue::Blank {
                            label: format!("{}_{label}", part.prefix),
                            scope: *scope,
                        },
                        TermValue::Literal {
                            lexical_form,
                            datatype,
                            language,
                            direction,
                        } => {
                            let quoted: Vec<String> = split_quoted(lexical_form, &known)
                                .into_iter()
                                .filter_map(|piece| match piece {
                                    Piece::Quoted(label) => Some(label.to_owned()),
                                    Piece::Text(_) | Piece::Plain => None,
                                })
                                .collect();
                            let text = TermValue::Literal {
                                lexical_form: without_quotes(lexical_form),
                                datatype: datatype.clone(),
                                language: language.clone(),
                                direction: *direction,
                            };
                            if quoted.is_empty() {
                                return text;
                            }
                            let label = format!("{}~{}", part.prefix, synthetic.get());
                            synthetic.set(synthetic.get() + 1);
                            pending.borrow_mut().push(Holder {
                                label: label.clone(),
                                text,
                                quoted,
                            });
                            TermValue::blank(label)
                        }
                        other => other.clone(),
                    },
                    |s, p, o| TermValue::Triple {
                        s: TermBox::new(s),
                        p: TermBox::new(p),
                        o: TermBox::new(o),
                    },
                )
            };
            let s =
                TermFactory::intern_value(&mut builder, &carry(&part.dataset.term_value(quad.s)))?;
            let p =
                TermFactory::intern_value(&mut builder, &carry(&part.dataset.term_value(quad.p)))?;
            let o =
                TermFactory::intern_value(&mut builder, &carry(&part.dataset.term_value(quad.o)))?;
            builder.push_quad(s, p, o, Some(graph))?;
            for holder in pending.into_inner() {
                let node = builder.intern_blank(&holder.label, purrdf_core::BlankScope::DEFAULT)?;
                let text = TermFactory::intern_value(&mut builder, &holder.text)?;
                builder.push_quad(node, value, text, Some(graph))?;
                for (index, label) in holder.quoted.iter().enumerate() {
                    let member = builder.intern_iri(&format!("{member_prefix}{}", index + 1))?;
                    builder.push_quad(node, member, nodes[label], Some(graph))?;
                }
            }
        }
    }
    for link in links {
        let (source, graph) = match link.source_role {
            SourceRole::DataGraph => (&nodes[1], DATA_LINK_GRAPH),
            SourceRole::ShapesGraph => (&nodes[2], SHAPES_LINK_GRAPH),
        };
        let (Some(&from), Some(&to)) = (
            nodes[0].get(&link.report.label),
            source.get(&link.source.label),
        ) else {
            return Err(GradeError::Malformed(format!(
                "the link from report blank node {} to source blank node {} names a node its graph does not hold",
                link.report.label, link.source.label
            )));
        };
        let graph = builder.intern_iri(graph)?;
        builder.push_quad(from, value, to, Some(graph))?;
    }
    let dataset = builder.freeze()?;
    let canonical =
        purrdf_core::try_canonicalize(&dataset, control).map_err(GradeError::Canonicalization)?;
    let label = |nodes: BTreeMap<String, TermId>| {
        nodes
            .into_iter()
            .map(|(label, id)| {
                canonical
                    .label(&id)
                    .map(|text| (label.clone(), text.to_owned()))
                    .ok_or_else(|| {
                        GradeError::Malformed(format!(
                            "the canonicalization issued no label for the blank node {label}"
                        ))
                    })
            })
            .collect::<Result<BTreeMap<_, _>, _>>()
    };
    let [report, data, shapes] = nodes;
    Ok(CarrierLabels {
        report: label(report)?,
        data: label(data)?,
        shapes: label(shapes)?,
    })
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
                .any(|line| line.contains("reference \\\\_:original")),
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

    /// A quoted label is the complete `BLANK_NODE_LABEL`: a label that contains
    /// `_`, `-` or an inner `.` is renamed whole, and a longer name that merely
    /// begins with a report blank's label is plain text, not that blank's rename.
    #[test]
    fn a_quoted_label_is_the_complete_blank_node_label() {
        let report = |blank: &str, quoted: &str| {
            listing(&format!(
                "_:r {RESULT} _:{blank} .\n_:{blank} {MESSAGE} \"returns _:{quoted}\" .\n"
            ))
        };
        let whole = report("a_b-c.d", "a_b-c.d");
        assert_eq!(whole, report("z", "z"));
        assert!(
            whole.iter().all(|line| !line.contains("a_b-c")),
            "{whole:?}"
        );
        // The blank node is `a`, and `a_tail` names no blank node of the report.
        let prefix = report("a", "a_tail");
        assert_eq!(prefix, report("q", "a_tail"));
        assert!(
            prefix.iter().any(|line| line.contains("_:a_tail")),
            "{prefix:?}"
        );
        assert_ne!(prefix, report("a", "a"));
    }

    /// Two reports are told apart when a literal quotes a blank node in one and
    /// merely spells the text a rename would produce in the other, while the same
    /// report under another blank labelling still lists identically.
    #[test]
    fn a_rename_is_not_confused_with_text_that_looks_like_it() {
        let quoting = |root: &str, result: &str| {
            listing(&format!(
                "_:{root} {RESULT} _:{result} .\n_:{result} {MESSAGE} \"reference _:{result}\" .\n"
            ))
        };
        let quoting_one = quoting("r", "x");
        let renamed = quoting_one
            .iter()
            .find_map(|line| line.split("reference ").nth(1))
            .expect("the message line")
            .trim_end_matches('"')
            .to_owned();
        let spelled = listing(&format!(
            "_:r {RESULT} _:x .\n_:x {MESSAGE} \"reference {renamed}\" .\n"
        ));
        assert_ne!(quoting_one, spelled);
        assert_eq!(quoting_one, quoting("q", "y"));
        // A backslash in the text is not an escape of the encoding.
        let slash = |text: &str| {
            listing(&format!(
                "_:r {RESULT} _:x .\n_:x {MESSAGE} \"reference {text}\" .\n"
            ))
        };
        assert_ne!(slash("\\\\_:y"), slash("_:y"));
    }

    /// The listing of a link does not depend on which of two source blank nodes
    /// that only symmetry separates the report links to, nor on their labels.
    #[test]
    fn links_to_symmetric_source_nodes_list_alike() {
        use purrdf_conformance_kit::report::{BlankCorrespondence, SourceRole};
        let parse = |text: &str| {
            purrdf::parse_dataset(text.as_bytes(), "application/n-triples", None)
                .expect("n-triples")
        };
        let report = parse(&format!(
            "_:r {RESULT} _:x .\n_:x <http://www.w3.org/ns/shacl#focusNode> _:f .\n"
        ));
        let empty = parse("");
        let listed = |data: &str, source: &str| {
            let data = parse(data);
            let (emitted, sources) = (
                super::super::blank_labels(&report),
                super::super::blank_labels(&data),
            );
            let links = [BlankCorrespondence {
                report: emitted["f"].clone(),
                source_role: SourceRole::DataGraph,
                source: sources[source].clone(),
            }];
            report_listing(&report, &links, &data, &empty, &mut control()).expect("listing")
        };
        let pair = "<http://example.org/a> <http://example.org/p> _:n1 .\n\
                    <http://example.org/a> <http://example.org/p> _:n2 .\n";
        let relabelled = "<http://example.org/a> <http://example.org/p> _:k9 .\n\
                          <http://example.org/a> <http://example.org/p> _:b1 .\n";
        let first = listed(pair, "n1");
        assert_eq!(first, listed(pair, "n2"));
        assert_eq!(first, listed(relabelled, "k9"));
        assert_eq!(first, listed(relabelled, "b1"));
    }

    /// Results that tie on every visible property are ordered by structure, so
    /// consistently renaming the blank nodes, those a literal quotes included,
    /// does not reorder them.
    #[test]
    fn tied_results_quoting_blank_nodes_list_the_same_under_renaming() {
        let report = |a: &str, b: &str, p: &str, q: &str| {
            listing(&format!(
                "_:r {RESULT} _:{a} .\n_:r {RESULT} _:{b} .\n\
                 _:{a} {MESSAGE} \"refers _:{p}\" .\n_:{b} {MESSAGE} \"refers _:{q}\" .\n\
                 _:{p} <http://example.org/n> \"1\" .\n_:{q} <http://example.org/n> \"2\" .\n"
            ))
        };
        let base = report("a", "b", "p", "q");
        assert_eq!(base, report("b", "a", "q", "p"));
        assert_eq!(base, report("x", "y", "zq", "zp"));
        assert_eq!(base, report("m", "l", "r1", "r0"));
        // The pairing of results with the nodes they quote is part of the report.
        let crossed = {
            listing(&format!(
                "_:r {RESULT} _:a .\n_:r {RESULT} _:b .\n\
                 _:a {MESSAGE} \"refers _:p\" .\n_:b {MESSAGE} \"refers _:p\" .\n\
                 _:p <http://example.org/n> \"1\" .\n_:q <http://example.org/n> \"2\" .\n"
            ))
        };
        assert_ne!(base, crossed);
    }

    /// A literal nested in a triple term that quotes a report blank node keeps
    /// the edge to that node: reports that differ only in which blank node the
    /// nested literal quotes list differently, and the same report under a
    /// consistent renaming of its blank nodes lists identically.
    #[test]
    fn a_nested_literal_quoting_a_blank_node_lists_by_the_node_it_quotes() {
        let report = |first: &str, second: &str, quoted: &str| {
            listing(&format!(
                "_:r {RESULT} _:x .\n\
                 _:x {VALUE} <<( <http://example.org/s> <http://example.org/p> \"see _:{quoted}\" )>> .\n\
                 _:{first} <http://example.org/n> \"1\" .\n\
                 _:{second} <http://example.org/n> \"2\" .\n"
            ))
        };
        let quotes_one = report("a", "b", "a");
        assert_ne!(quotes_one, report("a", "b", "b"));
        assert_eq!(quotes_one, report("k", "m", "k"));
        assert_eq!(quotes_one, report("m", "k", "m"));
        assert!(
            quotes_one.iter().all(|line| !line.contains("_:a")),
            "{quotes_one:?}"
        );
    }

    /// A nested literal keeps where its reference stands: two literals that differ
    /// only in which `_:` marker quotes the node, `"see _:p _:"` and
    /// `"see _: _:p"`, list differently.
    #[test]
    fn a_nested_literal_keeps_where_its_reference_stands() {
        let report = |literal: &str| {
            listing(&format!(
                "_:r {RESULT} _:x .\n\
                 _:x {VALUE} <<( <http://example.org/s> <http://example.org/p> \"{literal}\" )>> .\n\
                 _:p <http://example.org/n> \"1\" .\n"
            ))
        };
        let reference_first = report("see _:p _:");
        assert_ne!(reference_first, report("see _: _:p"));
        assert_eq!(reference_first, report("see _:p _:"));
    }

    /// Reports that link one focus node to different source nodes, or to the same
    /// source node through a different property, do not list alike, so the
    /// evidence digest taken over the listing separates different wrong links.
    #[test]
    fn different_wrong_links_list_differently() {
        use purrdf_conformance_kit::report::{BlankCorrespondence, SourceRole};
        let parse = |text: &str| {
            purrdf::parse_dataset(text.as_bytes(), "application/n-triples", None)
                .expect("n-triples")
        };
        let data = parse(
            "<http://example.org/a> <http://example.org/p> _:n1 .\n\
             <http://example.org/a> <http://example.org/p> _:n2 .\n\
             _:n1 <http://example.org/q> \"x\" .\n_:n2 <http://example.org/q> \"y\" .\n",
        );
        let empty = parse("");
        let listed = |property: &str, source: &str| {
            let report = parse(&format!(
                "_:r {RESULT} _:x .\n_:x <http://www.w3.org/ns/shacl#{property}> _:f .\n"
            ));
            let (emitted, sources) = (
                super::super::blank_labels(&report),
                super::super::blank_labels(&data),
            );
            let links = [BlankCorrespondence {
                report: emitted["f"].clone(),
                source_role: SourceRole::DataGraph,
                source: sources[source].clone(),
            }];
            report_listing(&report, &links, &data, &empty, &mut control()).expect("listing")
        };
        let right = listed("focusNode", "n1");
        assert_ne!(right, listed("focusNode", "n2"));
        assert_ne!(right, listed("value", "n1"));
        assert_eq!(right, listed("focusNode", "n1"));
    }
}
