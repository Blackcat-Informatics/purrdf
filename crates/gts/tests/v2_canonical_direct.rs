// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The direct fold-to-canonical writer agrees with write, read and compact,
//! and its compression level changes storage only.

use std::borrow::Cow;

use purrdf_gts::v2 as fixture_v2;
#[path = "support/registry.rs"]
mod registry;

use purrdf_core::canonical_labelling::{LabellingCapacity, Limit, LoweringRefusal};
use purrdf_gts::v2::{
    CanonicalBlob, CompactionOutcome, CompactionStop, ContentLabellingRefusal, FrameCompression,
    Line, RdfFold, ReadCapacity, ReadGraph, ReferenceFold, SegmentWriteError, SegmentWriter, Term,
    ValueName, compact, read, write_canonical_segment, write_rdf_segment,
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
    assert_eq!(&segment[..4], &[0x87, 1, 2, 3]);
    let ReadGraph::Second(source) = read(&segment, ReadCapacity::default()).unwrap() else {
        panic!("the plain segment reads as GTS v2 generation 2");
    };
    let limit = Limit::new(u64::MAX);
    let mut file_only = LabellingCapacity::new(u64::MAX, u64::MAX);
    assert!(
        source
            .label_content(limit, &mut file_only)
            .unwrap()
            .is_some()
    );
    let one_pass = file_only.total();
    let mut exact = LabellingCapacity::new(u64::MAX, one_pass);
    let compacted = compact(&source, None, limit, &mut exact, Vec::new()).unwrap();
    let CompactionOutcome::Written(pipeline) = compacted.outcome else {
        panic!("the plain fold compacts");
    };
    assert_eq!(exact.total(), one_pass);
    assert_eq!(&pipeline[..4], &[0x87, 1, 2, 3]);
    assert_eq!(direct(&fold, 12), pipeline);

    let mut insufficient = LabellingCapacity::new(u64::MAX, one_pass.checked_sub(1).unwrap());
    let mut untouched = Vec::new();
    let refused = compact(&source, None, limit, &mut insufficient, &mut untouched).unwrap();
    assert!(matches!(
        refused.outcome,
        CompactionOutcome::Stopped(CompactionStop::Labelling(
            ContentLabellingRefusal::Lowering(LoweringRefusal::Weight { .. })
        ))
    ));
    assert_eq!(untouched, [] as [u8; 0]);

    // Read reports still debit the own fold and the file fold separately.
    let mut report_capacity = LabellingCapacity::new(u64::MAX, one_pass);
    let report = source.label_read(limit, &mut report_capacity).unwrap();
    assert_eq!(report.segments.len(), 1);
    assert!(matches!(&report.segments[0].content_digest, Ok(Some(_))));
    assert!(matches!(
        report.file,
        Err(ContentLabellingRefusal::Lowering(
            LoweringRefusal::Weight { .. }
        ))
    ));
}

#[test]
fn a_noncurrent_suffix_prevents_whole_and_selected_segment_compaction() {
    use fixture_v2::{ReadFailure, compact_segment};

    let first = direct(&fold(3), 12);
    let opener = SegmentWriter::new(Vec::new()).unwrap().into_inner();
    let foreign = registry::future_segment(&opener);
    for (suffix, current) in [(&foreign, false), (&opener, true)] {
        let input = [first.as_slice(), suffix].concat();
        let ReadGraph::Second(source) = read(&input, ReadCapacity::default()).unwrap() else {
            panic!("expected generation 2");
        };
        for selected in [false, true] {
            let mut capacity = LabellingCapacity::new(u64::MAX, u64::MAX);
            let mut sink = Vec::new();
            let limit = Limit::new(u64::MAX);
            let result = if selected {
                compact_segment(&source, 0, None, limit, &mut capacity, &mut sink)
                    .map(Option::unwrap)
            } else {
                compact(&source, None, limit, &mut capacity, &mut sink)
            };
            if current {
                assert!(matches!(
                    result.unwrap().outcome,
                    CompactionOutcome::Written(_)
                ));
                assert_ne!(sink, [] as [u8; 0]);
            } else {
                assert!(matches!(result, Err(SegmentWriteError::SourceRead(error))
                    if error.offset == first.len() && matches!(error.failure, ReadFailure::Registry(4))));
                assert_eq!(sink, [] as [u8; 0]);
                assert_eq!(capacity.total(), 0);
            }
        }
    }
}

#[test]
fn an_omitted_binding_does_not_admit_single_segment_compaction() {
    let input = registry::linked_segment(
        include_bytes!("fixtures/v2/P3/bindings-forward-reference.bin"),
        3,
    );
    let ReadGraph::Second(source) = read(&input, ReadCapacity::default()).unwrap() else {
        panic!("the fixture reads as GTS v2");
    };
    assert_eq!(source.segment_extents().count(), 1);
    assert_eq!(source.left_out, 0);
    assert!(
        source
            .reference_findings
            .iter()
            .any(|finding| finding.forward_reference),
    );
    assert_own_fold_charge_precedes_file(&source);
}

fn assert_own_fold_charge_precedes_file(source: &purrdf_gts::v2::RdfGraph<'_>) {
    let limit = Limit::new(u64::MAX);
    let mut file_only = LabellingCapacity::new(u64::MAX, u64::MAX);
    assert!(
        source
            .label_content(limit, &mut file_only)
            .unwrap()
            .is_some()
    );
    let mut exact = LabellingCapacity::new(u64::MAX, file_only.total());
    let mut sink = Vec::new();
    let report = compact(source, None, limit, &mut exact, &mut sink).unwrap();
    assert!(matches!(
        report.outcome,
        CompactionOutcome::Stopped(CompactionStop::Labelling(
            ContentLabellingRefusal::Lowering(LoweringRefusal::Weight { .. })
        ))
    ));
    assert_eq!(sink, [] as [u8; 0]);
}

#[test]
fn compression_level_changes_storage_and_not_content() {
    let fold = fold(64);
    let fast = direct(&fold, 1);
    let reference = direct(&fold, 12);
    assert_ne!(fast, reference, "the level selects the stored payloads");
    let digest = |bytes: &[u8]| {
        let ReadGraph::Second(graph) = read(bytes, ReadCapacity::default()).unwrap() else {
            panic!("the canonical segment reads as GTS v2 generation 2");
        };
        graph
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

fn with_blobs(fold: &RdfFold, blobs: &[CanonicalBlob<'_>]) -> Result<Vec<u8>, SegmentWriteError> {
    write_canonical_segment(
        fold,
        &ReferenceFold::default(),
        blobs,
        FrameCompression::level(12).unwrap(),
        Limit::new(u64::MAX),
        &mut LabellingCapacity::new(u64::MAX, u64::MAX),
        Vec::new(),
    )
}

#[test]
fn declaration_order_does_not_change_the_bytes() {
    let fold = fold(8);
    let first: &[u8] = b"first blob";
    let second: &[u8] = b"second blob";
    let forward = with_blobs(
        &fold,
        &[
            CanonicalBlob::stored(first, vec![Cow::Borrowed("text/plain")]),
            CanonicalBlob::stored(second, vec![Cow::Borrowed("text/plain")]),
        ],
    )
    .unwrap();
    let reverse = with_blobs(
        &fold,
        &[
            CanonicalBlob::stored(second, vec![Cow::Borrowed("text/plain")]),
            CanonicalBlob::stored(first, vec![Cow::Borrowed("text/plain")]),
        ],
    )
    .unwrap();
    assert_eq!(forward, reverse);
}

#[test]
fn a_declared_blob_is_written_without_bytes_and_a_repeated_value_is_refused() {
    let fold = fold(8);
    let bytes: &[u8] = b"repeated";
    let named = ValueName::of(b"absent elsewhere");
    let accepted = with_blobs(&fold, &[CanonicalBlob::declared(named, vec![])]);
    assert!(
        accepted.is_ok(),
        "a blob the segment names without carrying it is valid"
    );
    let repeated = with_blobs(
        &fold,
        &[
            CanonicalBlob::stored(bytes, vec![]),
            CanonicalBlob::stored(bytes, vec![Cow::Borrowed("text/plain")]),
        ],
    );
    assert!(matches!(repeated, Err(SegmentWriteError::DuplicateBlob(_))));
    let same_digest_other_length = ValueName {
        digest: ValueName::of(bytes).digest,
        length: bytes.len() as u64 + 1,
    };
    let conflicting = with_blobs(
        &fold,
        &[
            CanonicalBlob::stored(bytes, vec![]),
            CanonicalBlob::declared(same_digest_other_length, vec![]),
        ],
    );
    assert!(matches!(
        conflicting,
        Err(SegmentWriteError::DuplicateBlob(_))
    ));
    let distinct = with_blobs(
        &fold,
        &[
            CanonicalBlob::stored(bytes, vec![]),
            CanonicalBlob::stored(b"other", vec![]),
        ],
    );
    assert!(distinct.is_ok(), "distinct values are written");
}

#[test]
fn a_declared_blob_is_written_as_a_read_of_the_segment_presents_it() {
    let name = ValueName::of(b"declared elsewhere");
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_external_blob(name, Some("text/plain")).unwrap();
    writer.add_commit().unwrap();
    let segment = writer.into_inner();
    let ReadGraph::Second(graph) = read(&segment, ReadCapacity::default()).unwrap() else {
        panic!("the plain segment reads as GTS v2 generation 2");
    };
    let CompactionOutcome::Written(pipeline) = compact(
        &graph,
        None,
        Limit::new(u64::MAX),
        &mut LabellingCapacity::new(u64::MAX, u64::MAX),
        Vec::new(),
    )
    .unwrap()
    .outcome
    else {
        panic!("the declared-blob segment compacts");
    };
    let declared = CanonicalBlob::declared(name, vec![Cow::Borrowed("text/plain")]);
    let direct = with_blobs(&RdfFold::default(), &[declared]).unwrap();
    assert_eq!(direct, pipeline);
}

#[test]
fn blob_media_types_are_written_in_the_order_a_read_gives_them() {
    let bytes: &[u8] = b"media order";
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_blob(bytes, Some("text/plain")).unwrap();
    writer.add_blob(bytes, Some("application/json")).unwrap();
    writer.add_commit().unwrap();
    let segment = writer.into_inner();
    let ReadGraph::Second(graph) = read(&segment, ReadCapacity::default()).unwrap() else {
        panic!("the plain segment reads as GTS v2 generation 2");
    };
    let CompactionOutcome::Written(pipeline) = compact(
        &graph,
        None,
        Limit::new(u64::MAX),
        &mut LabellingCapacity::new(u64::MAX, u64::MAX),
        Vec::new(),
    )
    .unwrap()
    .outcome
    else {
        panic!("the blob segment compacts");
    };
    let direct_blob = CanonicalBlob::stored(
        bytes,
        vec![
            Cow::Borrowed("application/json"),
            Cow::Borrowed("text/plain"),
        ],
    );
    let direct = with_blobs(&RdfFold::default(), &[direct_blob]).unwrap();
    assert_eq!(direct, pipeline);
}
