// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The direct fold-to-canonical writer agrees with write, read and compact,
//! and its compression level changes storage only.

use std::borrow::Cow;

use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};
use purrdf_gts::v2::{
    CompactionOutcome, FrameCompression, Line, RdfFold, ReadCapacity, ReadGraph, ReferenceFold,
    Term, compact, read, write_canonical_segment, write_rdf_segment,
};

fn fold(rows: u32) -> RdfFold {
    let mut fold = RdfFold::default();
    let predicate = fold
        .intern_term(Term::Iri(Cow::Borrowed("https://example.org/p")))
        .unwrap();
    let graph = fold
        .intern_term(Term::Iri(Cow::Borrowed("https://example.org/g")))
        .unwrap();
    for index in 0..rows {
        let subject = fold
            .intern_term(Term::Iri(Cow::Owned(format!(
                "https://example.org/s/{index}"
            ))))
            .unwrap();
        let object = fold
            .intern_term(Term::Iri(Cow::Owned(format!(
                "https://example.org/o/{}",
                index % 5
            ))))
            .unwrap();
        fold.add_line(Line::Quad([subject, predicate, object], Some(graph)))
            .unwrap();
    }
    fold
}

fn second(bytes: &[u8]) -> purrdf_gts::v2::RdfGraph<'_> {
    let ReadGraph::Second(graph) = read(bytes, ReadCapacity::default()).unwrap() else {
        panic!("the segment reads as GTS v2 generation 2");
    };
    graph
}

fn direct(fold: &RdfFold, level: i32) -> Vec<u8> {
    let compression = FrameCompression::level(level).unwrap();
    write_canonical_segment(
        fold,
        &ReferenceFold::default(),
        &[],
        compression,
        Limit::new(u64::MAX),
        &mut LabellingCapacity::new(u64::MAX, u64::MAX),
        Vec::new(),
    )
    .unwrap()
}

#[test]
fn direct_canonical_output_equals_write_read_compact_at_the_reference_level() {
    let fold = fold(64);
    let segment = write_rdf_segment(&fold, Vec::new()).unwrap();
    let source = second(&segment);
    let compacted = compact(
        &source,
        None,
        Limit::new(u64::MAX),
        &mut LabellingCapacity::new(u64::MAX, u64::MAX),
        Vec::new(),
    )
    .unwrap();
    let CompactionOutcome::Written(pipeline) = compacted.outcome else {
        panic!("the plain fold compacts");
    };
    assert_eq!(direct(&fold, 12), pipeline);
}

#[test]
fn compression_level_changes_storage_and_not_content() {
    let fold = fold(64);
    let fast = direct(&fold, 1);
    let reference = direct(&fold, 12);
    assert_ne!(fast, reference, "the level selects the stored payloads");
    let digest = |bytes: &[u8]| {
        second(bytes)
            .label_read(
                Limit::new(u64::MAX),
                &mut LabellingCapacity::new(u64::MAX, u64::MAX),
            )
            .unwrap()
            .segments[0]
            .content_digest
            .as_ref()
            .unwrap()
            .expect("the canonical segment has a content digest")
    };
    assert_eq!(digest(&fast), digest(&reference));
}
