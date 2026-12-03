// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Whole-file delivery over frozen P7 ordering vectors.

use purrdf_gts::v2::{
    Line, OrderedContent, RdfGraph, ReadGraph, ReadLabellingLimits, ReadLimits, ResolvedLeaf,
    SignatureInputs, Suppression, Term, TermId, WholeFileRead, read_with_file_outcome,
};
use purrdf_lex::cbor::{self, Limits};

const CANONICAL_ORDERS: [&[u8]; 3] = [
    include_bytes!("fixtures/v2/P7/read__content-order.file-order-a.bin"),
    include_bytes!("fixtures/v2/P7/read__content-order.file-order-b.bin"),
    include_bytes!("fixtures/v2/P7/read__content-order.canonical-file.bin"),
];

fn limits(lines_per_fold: u64) -> ReadLimits {
    let mut limits = ReadLimits::default();
    limits.labelling = Some(ReadLabellingLimits {
        lines_per_fold,
        ..ReadLabellingLimits::default()
    });
    limits
}

fn file_labelling_refusal_count(graph: &RdfGraph<'_>) -> usize {
    let mut record = Vec::new();
    graph
        .write_file_read_result(&mut record)
        .expect("the file report writes");
    let record = cbor::decode_deterministic(&record, Limits::DEFAULT).expect("the report is CBOR");
    let findings = record.as_array().expect("P7 file result is an array")[2]
        .as_array()
        .expect("the third field is the file finding list");
    findings
        .iter()
        .filter(|finding| {
            finding.as_array().expect("a finding is an array")[0]
                .as_integer()
                .map(i128::from)
                == Some(26)
        })
        .count()
}

fn iri<'a>(content: &OrderedContent<'a, '_>, id: TermId) -> &'a str {
    let Some(Term::Iri(iri)) = content.term(id) else {
        panic!("the fixture names an IRI");
    };
    iri
}

fn row_names<'a>(content: &OrderedContent<'a, '_>, row: Line) -> Vec<&'a str> {
    match row {
        Line::Quad(terms, graph) => terms
            .into_iter()
            .chain(graph)
            .map(|id| iri(content, id))
            .collect(),
        Line::EmptyGraph(id) => vec![iri(content, id)],
        _ => panic!("the fixture contains only quads and an empty graph"),
    }
}

#[test]
fn whole_delivery_matches_the_canonical_file_across_arrival_orders() {
    let keys = SignatureInputs::default();
    for input in CANONICAL_ORDERS {
        let read = read_with_file_outcome(input, limits(u64::MAX), &keys, None)
            .expect("the frozen input opens");
        let content = read
            .ordered_content()
            .expect("the fold orders")
            .expect("the fold exists");
        let rows: Vec<_> = content
            .lines()
            .iter()
            .map(|&line| row_names(&content, line))
            .collect();
        assert_eq!(
            rows,
            [
                vec!["http://e/b", "http://e/p", "http://e/a"],
                vec!["http://e/a", "http://e/p", "http://e/b"],
                vec!["http://e/a", "http://e/p", "http://e/a", "http://e/g"],
                vec!["http://e/h"],
            ],
        );
        let visible: Vec<_> = content
            .visible_lines()
            .map(|line| row_names(&content, line))
            .collect();
        assert_eq!(visible, rows[2..]);
        let graphs: Vec<_> = content
            .visible_graphs()
            .iter()
            .map(|id| id.map(|term| iri(&content, term)))
            .collect();
        assert_eq!(graphs, [Some("http://e/g"), Some("http://e/h")]);
        assert_eq!(content.suppressions().len(), 1);
    }
}

#[test]
fn refusal_keeps_typed_content_in_source_blank_order() {
    let input = include_bytes!("fixtures/v2/P7/read__content-order-term-places.bin");
    let keys = SignatureInputs::default();
    let read = read_with_file_outcome(input, limits(1), &keys, None).expect("the file opens");
    let WholeFileRead::Opened(file) = &read else {
        panic!("the file opens")
    };
    let ReadGraph::Second(graph) = &file.graph else {
        panic!("the file uses the second generation")
    };
    assert!(
        graph
            .read_labelling()
            .expect("labelling was attempted")
            .file
            .is_err()
    );
    assert_eq!(file_labelling_refusal_count(graph), 1);
    let content = read
        .ordered_content()
        .expect("fallback orders")
        .expect("fallback delivers content");
    let places: Vec<_> = content
        .lines()
        .iter()
        .map(|line| {
            let Line::Quad([subj, _, _], _) = *line else {
                panic!("the fixture has quads")
            };
            let Some(Term::Blank { label, .. }) = content.term(subj) else {
                panic!("the quads name source blanks")
            };
            (label.as_ref(), content.term_place(subj))
        })
        .collect();
    assert_eq!(
        places,
        [(b"a".as_slice(), Some(2)), (b"b".as_slice(), Some(3))]
    );
}

#[test]
fn held_content_does_not_turn_successful_labelling_into_a_refusal() {
    let input = include_bytes!("fixtures/v2/P7/read__content-order-held.bin");
    let keys = SignatureInputs::default();
    let read =
        read_with_file_outcome(input, limits(u64::MAX), &keys, None).expect("the file opens");
    let WholeFileRead::Opened(file) = &read else {
        panic!("the file opens")
    };
    let ReadGraph::Second(graph) = &file.graph else {
        panic!("the file uses the second generation")
    };
    let Ok(Some(labels)) = &graph
        .read_labelling()
        .expect("labelling was attempted")
        .file
    else {
        panic!("labelling succeeds despite the held row")
    };
    assert_eq!(labels.content_digest, None);
    assert_eq!(file_labelling_refusal_count(graph), 0);
    let content = read
        .ordered_content()
        .expect("placed content orders")
        .expect("readable content remains");
    assert_eq!(content.lines().len(), 1);
}

#[test]
fn fallback_visibility_drops_the_hidden_row_without_removing_the_live_graph() {
    let input = include_bytes!("fixtures/v2/P7/read__content-order-hidden.bin");
    let keys = SignatureInputs::default();
    let read = read_with_file_outcome(input, limits(1), &keys, None).expect("the file opens");
    let content = read
        .ordered_content()
        .expect("fallback orders")
        .expect("the fold exists");
    let [first, second] = content.lines() else {
        panic!("the fixture contains two rows")
    };
    assert_ne!(first, second);
    // The source suppresses the row with blank label `a`, which moves
    // from second in the source frame to first in the fallback order.
    assert_eq!(content.visible_lines().collect::<Vec<_>>(), [*second]);
    let Line::Quad(_, graph) = second else {
        panic!("the visible line is a quad")
    };
    assert_eq!(content.visible_graphs(), [*graph]);
}

#[test]
fn ordered_reference_records_keep_their_original_visibility() {
    let input = include_bytes!("fixtures/v2/P3/fold-delivery-order.bin");
    let keys = SignatureInputs::default();
    let read =
        read_with_file_outcome(input, limits(u64::MAX), &keys, None).expect("the file opens");
    let content = read
        .ordered_content()
        .expect("content orders")
        .expect("the fold exists");
    let names = |term: &ResolvedLeaf| {
        let ResolvedLeaf::Named(term) = term else {
            panic!("the binding names a term")
        };
        iri(&content, *term)
    };
    let bindings: Vec<_> = content
        .bindings()
        .map(|binding| names(&binding.term))
        .collect();
    assert_eq!(bindings, ["http://e/s", "http://e/z"]);
    let visible: Vec<_> = content
        .visible_bindings()
        .map(|binding| names(&binding.term))
        .collect();
    assert_eq!(visible, ["http://e/s"]);
    let suppressions: Vec<_> = content.suppressions().collect();
    assert!(matches!(
        suppressions.as_slice(),
        [
            Suppression::Term(_),
            Suppression::Quad(..),
            Suppression::Graph(_)
        ]
    ));
    assert_eq!(content.blobs().len(), 1);
    assert_eq!(content.visible_blobs().count(), 1);
}

#[test]
fn item_refusal_delivers_no_fold() {
    let keys = SignatureInputs::default();
    let mut limits = limits(u64::MAX);
    limits.second_generation.items = 1;
    let read =
        read_with_file_outcome(CANONICAL_ORDERS[0], limits, &keys, None).expect("the file opens");
    assert!(
        read.ordered_content()
            .expect("the item refusal is a read outcome")
            .is_none()
    );
}
