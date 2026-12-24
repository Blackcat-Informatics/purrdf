// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Canonical labels, compaction and closing indexes.

use super::{
    ContentLabellingRefusal, FileEnd, FrameField, Header, IndexStorageItem, Item,
    LabellingCapacity, Limit, Line, LinkState, LoweringRefusal, NonZeroU64, PayloadOutcome,
    PayloadRefusal, Quantity, RdfFold, RdfGraph, ReadCapacity, ReadFailure, ReadGraph, ReadLimits,
    Refusal, SegmentWriteError, SegmentWriter, Term, ViewError, fixture_v2, head, read_with_limits,
    registry, relink_frame, resync_opener_at, second, second_at_capacity, write_header,
    write_indexed_rdf_segment,
};

#[test]
fn labelling_size_counts_values_and_nested_candidates() {
    for (fixture, expected) in [
        (
            include_bytes!("../fixtures/v2/P3/labelling-size-values.bin").as_slice(),
            3,
        ),
        (
            include_bytes!("../fixtures/v2/P3/labelling-size-at-capacity.bin").as_slice(),
            8,
        ),
        (
            include_bytes!("../fixtures/v2/P3/lowering-shared-nested-term.bin").as_slice(),
            4,
        ),
    ] {
        assert_eq!(second(fixture).labelling_size(), Some(expected));
    }
}

#[test]
fn labelling_size_counts_rows_before_the_file_union() {
    let once = include_bytes!("../fixtures/v2/P3/labelling-size-equal-folds.a.bin").as_slice();
    let twice = include_bytes!("../fixtures/v2/P3/labelling-size-equal-folds.b.bin").as_slice();
    for (fixture, expected) in [(once, 1), (twice, 2)] {
        let graph = second(fixture);
        assert_eq!(graph.rdf.lines().count(), 1);
        assert_eq!(graph.labelling_size(), Some(expected));
    }
    let combined = [once, twice].concat();
    let graph = second(&combined);
    assert_eq!(graph.rdf.lines().count(), 1);
    assert_eq!(graph.labelling_size(), Some(3));
}

#[test]
fn canonical_fold_digests_match_the_frozen_rdf_and_record_cases() {
    let cases: &[(&str, &[u8], &str)] = &[
        (
            "terms-language-case-distinct.bin",
            include_bytes!("../fixtures/v2/P3/terms-language-case-distinct.bin"),
            "71882498cb465cd1899e49e1c5e95be6833190dead0f2bfc26d2eef007dd9185",
        ),
        (
            "record-binding-payload.bin",
            include_bytes!("../fixtures/v2/P3/record-binding-payload.bin"),
            "f61c86e9e46b46bb0e9e700d6eea2046414de00636197dd096ac781b6602e806",
        ),
        (
            "record-blob-declaration-payload.bin",
            include_bytes!("../fixtures/v2/P3/record-blob-declaration-payload.bin"),
            "9e465bb2fed64a5a232ddab87aea45d2f08eecbf559c2b2c2ce2414fadd2534f",
        ),
        (
            "record-suppression-payload-each-kind.term.bin",
            include_bytes!("../fixtures/v2/P3/record-suppression-payload-each-kind.term.bin"),
            "dcba7df16bea0b1060d6dbb93bae06cc4853d1deebf441b62efeb6caacb92737",
        ),
        (
            "record-suppression-payload-each-kind.quad.bin",
            include_bytes!("../fixtures/v2/P3/record-suppression-payload-each-kind.quad.bin"),
            "5e2f3c1ffcd2d196114610050215dcf2f5ed51a8cbaae53a30584e7993088f81",
        ),
        (
            "record-suppression-payload-each-kind.reifier.bin",
            include_bytes!("../fixtures/v2/P3/record-suppression-payload-each-kind.reifier.bin"),
            "ffa642259223eda7f41c2152c78684e2b1a395d8b6df41f5e92648b73b2dbbeb",
        ),
        (
            "record-suppression-payload-each-kind.graph.bin",
            include_bytes!("../fixtures/v2/P3/record-suppression-payload-each-kind.graph.bin"),
            "ef6b05f48eece7f2e0d6934180bc7f822722a4d98419c3688c2232216b06cc3f",
        ),
        (
            "record-suppression-payload-each-kind.blob.bin",
            include_bytes!("../fixtures/v2/P3/record-suppression-payload-each-kind.blob.bin"),
            "4abec9369e801e0340e826fba9c1cbe794ac033ad24555a24a7fabd16dc5b0b4",
        ),
        (
            "record-suppression-payload-each-kind.reifier_binding.bin",
            include_bytes!(
                "../fixtures/v2/P3/record-suppression-payload-each-kind.reifier_binding.bin"
            ),
            "e19a212bbbc470cef4db2fa4f12d0625a216d187463dc3ac0633bd3944dbf882",
        ),
        (
            "record-suppression-payload-each-kind.annotation.bin",
            include_bytes!("../fixtures/v2/P3/record-suppression-payload-each-kind.annotation.bin"),
            "762fd916c9588ca99e788c43f0cdd2aefe1476fba38660d9d45b794d9c42ad07",
        ),
        (
            "record-suppression-payload-each-kind.binding.bin",
            include_bytes!("../fixtures/v2/P3/record-suppression-payload-each-kind.binding.bin"),
            "c561c18521fe961a096ad606f2b51c19d3c9d46122606c93b61d350d80496435",
        ),
        (
            "record-value-payload.bin",
            include_bytes!("../fixtures/v2/P3/record-value-payload.bin"),
            "7e9b8b112bc850aea958dcf0ca078c6bc15765881f7c03bfa6ff34db504a31a6",
        ),
        (
            "record-unnamed-slot.bin",
            include_bytes!("../fixtures/v2/P3/record-unnamed-slot.bin"),
            "172c9494c28835931c353d53ad0a9c3d762e9ab9d1408398c3b80e9c7c63ec6f",
        ),
        (
            "record-triple-slot.bin",
            include_bytes!("../fixtures/v2/P3/record-triple-slot.bin"),
            "c485d86fd38be9ca53e5541cc22defa9521b9859d50576aeefdc1a9f8fa59475",
        ),
        (
            "lowering-shared-nested-term.bin",
            include_bytes!("../fixtures/v2/P3/lowering-shared-nested-term.bin"),
            "853c3df985fae8a03b883886688d4ee7e3b4cb6abfc5beb8754f7e3678e72226",
        ),
        (
            "canonical-annotations-sum.source.bin",
            include_bytes!("../fixtures/v2/P3/canonical-annotations-sum.source.bin"),
            "107d2c5c119361a3e38695dab12dc664188db3fbf048e683bbdf97b2fdb3bab6",
        ),
        (
            "canonical-annotations-sum.canonical.bin",
            include_bytes!("../fixtures/v2/P3/canonical-annotations-sum.canonical.bin"),
            "107d2c5c119361a3e38695dab12dc664188db3fbf048e683bbdf97b2fdb3bab6",
        ),
    ];
    for &(name, bytes, digest) in cases {
        let graph = second(bytes);
        let mut capacity = LabellingCapacity::new(u64::MAX, u64::MAX);
        let result = graph
            .label_content(Limit::new(0), &mut capacity)
            .unwrap()
            .unwrap();
        assert_eq!(
            result.content_digest,
            Some(purrdf_hash::hex::decode_32_canonical(digest).unwrap()),
            "{name}",
        );
        let emitted = result
            .canonical_lines()
            .iter()
            .map(|line| line.len() as u64)
            .sum::<u64>();
        assert_eq!(capacity.total(), emitted, "{name}");
    }
}

#[test]
fn canonical_fold_checks_limits_in_order_and_labels_readable_held_content() {
    let width = second(include_bytes!(
        "../fixtures/v2/P3/annotations-count-overflow.bin"
    ));
    assert!(matches!(
        width.label_content(Limit::new(0), &mut LabellingCapacity::new(0, 0)),
        Err(ViewError::Lowering(LoweringRefusal::Size { .. }))
    ));
    assert!(matches!(
        width.label_content(Limit::new(0), &mut LabellingCapacity::new(u64::MAX, 0)),
        Err(ViewError::Lowering(LoweringRefusal::Weight { .. }))
    ));
    assert!(matches!(
        width.label_content(
            Limit::new(0),
            &mut LabellingCapacity::new(u64::MAX, u64::MAX)
        ),
        Err(ViewError::Refused(Refusal::Width {
            quantity: Quantity::Count
        }))
    ));

    let nested = second(include_bytes!(
        "../fixtures/v2/P3/lowering-shared-nested-term.bin"
    ));
    let mut capacity = LabellingCapacity::new(4, 270);
    let labelled = nested
        .label_content(Limit::new(0), &mut capacity)
        .unwrap()
        .unwrap();
    assert_eq!(labelled.lines.len(), 3);
    assert_eq!(capacity.total(), 270);
    assert!(matches!(
        nested.label_content(Limit::new(0), &mut LabellingCapacity::new(4, 269)),
        Err(ViewError::Lowering(LoweringRefusal::Weight {
            weight: 270,
            ..
        }))
    ));
    let held = second(include_bytes!("../fixtures/v2/P3/labelling-held-fold.bin"));
    assert!(matches!(
        held.label_content(
            Limit::new(0),
            &mut LabellingCapacity::new(u64::MAX, u64::MAX)
        ),
        Err(ViewError::Refused(Refusal::Limit { .. }))
    ));
    let labelled = held
        .label_content(
            Limit::new(1 << 40),
            &mut LabellingCapacity::new(u64::MAX, u64::MAX),
        )
        .unwrap()
        .unwrap();
    assert_eq!(labelled.content_digest, None);
    assert!(!labelled.lines.is_empty());
}

#[test]
fn own_fold_only_resolves_values_from_its_segment() {
    let graph = second(include_bytes!(
        "../fixtures/v2/P3/content-digest-own-fold-value-elsewhere.bin"
    ));
    let report = graph
        .label_read(
            Limit::new(0),
            &mut LabellingCapacity::new(u64::MAX, u64::MAX),
        )
        .unwrap();
    let [declaring, referencing] = report.segments.as_slice() else {
        panic!("the vector has two readable segments");
    };
    assert_eq!(declaring.segment, 0);
    assert_eq!(referencing.segment, 1);
    let digest = purrdf_hash::hex::decode_32_canonical;
    assert_eq!(
        *declaring.content_digest.as_ref().unwrap(),
        digest("bf4b40a613c1cc97ababeccefc1c1c810dde52818d8928603f2180376f06fb5e")
    );
    assert_eq!(*referencing.content_digest.as_ref().unwrap(), None);
    assert_eq!(
        report.file.unwrap().unwrap().content_digest,
        digest("32eaa574d4ae4e3e6ac525138ba9413b07a0dffb9f03be55fb84d00196b223dd")
    );
}

#[test]
fn own_folds_charge_the_shared_weight_before_the_file() {
    use purrdf_gts::v2::{CompactionOutcome, CompactionStop, compact, compact_segment};

    let sample = include_bytes!("../fixtures/v2/P3/labelling-weight-segments.bin");
    let bytes: Vec<_> = second(sample)
        .segment_extents()
        .flat_map(|(_, span)| registry::linked_segment(&sample[span], 3))
        .collect();
    let graph = second(&bytes);
    let digest = purrdf_hash::hex::decode_32_canonical;
    let first = digest("f6647933b9cceeb3019f29a32e081a6f50e527cda08eabc85248469f4a1b1d7e");
    let second = digest("a42ff597f065d0796001bc63dc89a1a2976520f81c82217a0c9bfe6793453b21");
    let file = digest("3fcec7b269705554deedfa6e5a74cdce6f7969618664099f6640fb9b5b76e3a0");
    for (limit, admitted) in [(240, 240), (239, 120), (119, 60)] {
        let mut capacity = LabellingCapacity::new(u64::MAX, limit);
        let report = graph.label_read(Limit::new(0), &mut capacity).unwrap();
        assert_eq!(capacity.total(), admitted);
        let [one, two] = report.segments.as_slice() else {
            panic!("the vector has two readable segments");
        };
        assert_eq!(*one.content_digest.as_ref().unwrap(), first);
        if limit == 119 {
            assert!(matches!(
                &two.content_digest,
                Err(ContentLabellingRefusal::Lowering(LoweringRefusal::Weight {
                    weight: 60,
                    total: 60,
                    ..
                }))
            ));
        } else {
            assert_eq!(*two.content_digest.as_ref().unwrap(), second);
        }
        if limit == 240 {
            assert_eq!(report.file.unwrap().unwrap().content_digest, file);
        } else {
            assert!(matches!(report.file, Err(ContentLabellingRefusal::Lowering(
                LoweringRefusal::Weight { weight: 120, total, .. }
            )) if total == admitted));
        }
        let mut fresh = LabellingCapacity::new(u64::MAX, limit);
        let mut sink = Vec::new();
        let compacted = compact(&graph, None, Limit::new(0), &mut fresh, &mut sink).unwrap();
        if limit == 240 {
            assert!(matches!(compacted.outcome, CompactionOutcome::Written(_)));
        } else {
            assert!(matches!(
                compacted.outcome,
                CompactionOutcome::Stopped(CompactionStop::Labelling(
                    ContentLabellingRefusal::Lowering(LoweringRefusal::Weight { total, .. })
                )) if total == admitted
            ));
            assert_eq!(sink, [] as [u8; 0]);
        }
        assert_eq!(fresh.total(), admitted);
    }

    for weight in [119, 120] {
        let mut capacity = LabellingCapacity::new(u64::MAX, weight);
        let mut sink = Vec::new();
        let result = compact_segment(&graph, 1, None, Limit::new(0), &mut capacity, &mut sink)
            .unwrap()
            .unwrap();
        if weight == 119 {
            assert!(matches!(
                result.outcome,
                CompactionOutcome::Stopped(CompactionStop::Labelling(
                    ContentLabellingRefusal::Lowering(LoweringRefusal::Weight { total: 60, .. })
                ))
            ));
            assert_eq!(sink, [] as [u8; 0]);
            assert_eq!(capacity.total(), 60);
        } else {
            assert!(matches!(result.outcome, CompactionOutcome::Written(_)));
            assert_eq!(capacity.total(), 120);
            let graph = second_at_capacity(&sink, ReadCapacity::default());
            let report = graph
                .label_read(
                    Limit::new(0),
                    &mut LabellingCapacity::new(u64::MAX, u64::MAX),
                )
                .unwrap();
            assert_eq!(report.file.unwrap().unwrap().content_digest, second);
        }
    }
}

#[test]
fn compacting_an_own_fold_preserves_local_blank_nodes_and_reports_file_coverage() {
    use purrdf_gts::v2::{
        CanonicalLabellingCheck, CanonicalStructureCheck, CompactionOutcome, compact_segment,
    };

    let fixture = fixture_v2::rdf_segment_bytes(
        &second(include_bytes!(
            "../fixtures/v2/P7/canonical__labels-automorphic.bin"
        ))
        .rdf,
    )
    .unwrap();
    let input = [fixture.as_slice(), fixture.as_slice(), &[0x82]].concat();
    let graph = second(&input);
    let limit = Limit::new(u64::MAX);
    let mut budget = LabellingCapacity::new(u64::MAX, u64::MAX);
    let report = graph.label_read(limit, &mut budget).unwrap();
    let expected = *report.segments[1].content_digest.as_ref().unwrap();
    assert!(expected.is_some());
    assert_ne!(report.file.unwrap().unwrap().content_digest, expected);

    let mut budget = LabellingCapacity::new(u64::MAX, u64::MAX);
    let compacted = compact_segment(&graph, 1, None, limit, &mut budget, Vec::new())
        .unwrap()
        .unwrap();
    assert_eq!((compacted.end, compacted.left_out), (FileEnd::Torn, 1));
    let CompactionOutcome::Written(bytes) = compacted.outcome else {
        panic!("the selected own fold is fully readable");
    };
    let report = second(&bytes)
        .label_read(limit, &mut LabellingCapacity::new(u64::MAX, u64::MAX))
        .unwrap();
    assert_eq!(report.file.unwrap().unwrap().content_digest, expected);
    assert_eq!(
        report.segments[0].canonical.structure,
        CanonicalStructureCheck::Verified
    );
    assert_eq!(
        report.segments[0].canonical.labelling,
        CanonicalLabellingCheck::Verified
    );
}

#[test]
fn indexed_writer_closes_the_written_fold_and_checks_labelling_before_output() {
    let mut fold = RdfFold::default();
    let subject = fold
        .intern_term(Term::Blank {
            segment: 8,
            label: b"source".as_slice().into(),
        })
        .unwrap();
    let predicate = fold
        .intern_term(Term::Iri("https://example.org/p".into()))
        .unwrap();
    let object = fold
        .intern_term(Term::Iri("https://example.org/o".into()))
        .unwrap();
    let graph_name = fold
        .intern_term(Term::Iri("https://example.org/g".into()))
        .unwrap();
    let row = [subject, predicate, object];
    fold.add_line(Line::Quad(row, Some(graph_name))).unwrap();
    fold.add_line(Line::Quad(row, None)).unwrap();

    let mut output = Vec::new();
    assert!(matches!(
        write_indexed_rdf_segment(
            &fold,
            Limit::new(0),
            &mut LabellingCapacity::new(1, u64::MAX),
            &mut output
        ),
        Err(SegmentWriteError::Labelling(ViewError::Lowering(
            LoweringRefusal::Size { .. }
        )))
    ));
    assert_eq!(output, [] as [u8; 0]);

    let bytes = write_indexed_rdf_segment(
        &fold,
        Limit::new(0),
        &mut LabellingCapacity::new(2, u64::MAX),
        output,
    )
    .unwrap();
    let graph = second(&bytes);
    assert_eq!(graph.rdf.lines().count(), 2);
    let [index] = graph.index_checks.as_slice() else {
        panic!("one closing index was written");
    };
    let prefix = index.prefix.as_ref().unwrap();
    assert!(prefix.head_matches && prefix.root_matches && prefix.type_runs_match);
    assert_eq!(prefix.graph_directory_matches, Some(true));
    assert_eq!(prefix.pack_members_match, Some(true));
    let parity = graph.frame_wire.last().unwrap();
    assert_eq!(
        parity.frame_type,
        Some(purrdf_gts::v2::FrameType::Parity as u64)
    );
    assert!(parity.offset > index.offset);
    assert_eq!(graph.parity_findings, []);
    assert_eq!(graph.index_storage_findings, []);
    let locator_offset = bytes.len() - 11;
    let locator = &bytes[locator_offset..];
    assert_eq!(&locator[..3], &[0x82, 0x03, 0x1b]);
    assert_eq!(
        u64::from_be_bytes(locator[3..].try_into().unwrap()),
        (locator_offset - index.offset) as u64,
    );
    let report = graph
        .label_read(Limit::new(0), &mut LabellingCapacity::new(2, u64::MAX))
        .unwrap();
    let claims = report.segments[0].closing_index.unwrap();
    assert!(claims.statistics_match && claims.content_digest_matches);
}

#[test]
fn canonical_structure_locates_the_first_noncanonical_item() {
    use purrdf_gts::v2::CanonicalStructureDifference::{
        Bindings, BlobRegion, Commit, FrameSequence, Header, Index, Rows, Suppression, Terms,
        ValueRegion,
    };
    use purrdf_gts::v2::{CanonicalDifferenceReason, CanonicalStructureCheck, FrameType};

    macro_rules! fixture {
        ($name:literal) => {
            include_bytes!(concat!("../fixtures/v2/P7/", $name, ".bin")).as_slice()
        };
    }
    let check = |bytes: &[u8]| {
        let graph = second(bytes);
        let report = graph
            .label_read(
                Limit::new(0),
                &mut LabellingCapacity::new(u64::MAX, u64::MAX),
            )
            .unwrap();
        report.segments[0].canonical
    };
    let good = canonical_sample();
    assert_eq!(check(&good).structure, CanonicalStructureCheck::Verified);
    let source = second(&good);
    let parity = source.frame_wire.last().unwrap();
    assert_eq!(parity.frame_type, Some(FrameType::Parity as u64));
    let without_parity = &good[..parity.offset];
    let without_locator = &good[..good.len() - 11];
    let mut with_lineage = Vec::new();
    write_header(
        &mut with_lineage,
        None,
        Some(fixture_v2::CanonicalForm::V1),
        Some(fixture_v2::Lineage {
            previous_head: &[0; 32],
            ordinal: NonZeroU64::MIN,
        }),
    )
    .unwrap();
    for (bytes, rule, at) in [
        (with_lineage.as_slice(), Header, 0),
        (fixture!("canonical__check__signature-added"), Commit, 5),
        (without_locator, FrameSequence, parity.position + 2),
        (
            fixture!("canonical__check__first-difference__terms.terms-out-of-order"),
            Terms,
            2,
        ),
        (
            fixture!("canonical__check__first-difference__rows.rows-out-of-order"),
            Rows,
            3,
        ),
        (
            fixture!("canonical__check__first-difference__value_region.values-swapped"),
            ValueRegion,
            1,
        ),
        (
            fixture!("canonical__check__first-difference__blob_region.members-reversed"),
            BlobRegion,
            1,
        ),
        (
            fixture!("canonical__check__first-difference__bindings.entries-swapped"),
            Bindings,
            5,
        ),
        (
            fixture!("canonical__check__first-difference__suppression.entries-swapped"),
            Suppression,
            6,
        ),
        (
            fixture!("canonical__check__first-difference__commit.count-one-too-high"),
            Commit,
            7,
        ),
        (
            fixture!("canonical__check__first-difference__index.frame-count-one-too-high"),
            Index,
            8,
        ),
        (
            fixture!("canonical__check__two-differences.one-position"),
            Index,
            8,
        ),
        (without_parity, FrameSequence, parity.position),
    ] {
        let probe;
        let bytes = if matches!(rule, Header | FrameSequence) {
            bytes
        } else {
            probe = registry::linked_segment(bytes, 3);
            &probe
        };
        let actual = check(bytes);
        assert!(
            matches!(actual.structure, CanonicalStructureCheck::Failed { position, difference, .. }
            if position == at && difference == rule),
            "{rule:?} at {at}: {actual:?}"
        );
        let first = actual.first_difference.unwrap();
        assert_eq!(
            (first.position, first.reason),
            (at, CanonicalDifferenceReason::Structure(rule))
        );
    }
}

// Use the sample's terms, references and objects as data. Author a fresh
// source so compaction sees a registry 3 file with its own chain and commit.
fn compaction_input(sample: &[u8]) -> Vec<u8> {
    let graph = second(sample);
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    for blob in &graph.blobs {
        writer
            .add_blob(&blob.bytes, blob.media_type.as_deref())
            .unwrap();
    }
    for blob in &graph.external_blobs {
        writer
            .add_external_blob(blob.name, blob.media_type.as_deref())
            .unwrap();
    }
    writer
        .add_rdf_with_references(&graph.rdf, &graph.references)
        .unwrap();
    writer.add_commit().unwrap();
    writer.into_inner()
}

fn sample_input() -> Vec<u8> {
    let mut fold = RdfFold::default();
    // The terms payload must reach the reference encoder's size threshold.
    let graph = fold
        .intern_term(Term::Iri(
            "https://example.org/graphs/canonical/terms/with-a-long-storage-payload".into(),
        ))
        .unwrap();
    fold.add_line(Line::EmptyGraph(graph)).unwrap();
    fixture_v2::rdf_segment_bytes(&fold).unwrap()
}

/// An ordinary canonical construction with terms, rows and a closing index.
fn canonical_sample() -> Vec<u8> {
    use purrdf_gts::v2::{CompactionOutcome, compact};

    let input = sample_input();
    let source = second(&input);
    let output = compact(
        &source,
        None,
        Limit::new(0),
        &mut LabellingCapacity::new(u64::MAX, u64::MAX),
        Vec::new(),
    )
    .unwrap();
    let CompactionOutcome::Written(bytes) = output.outcome else {
        panic!("expected a compactable fold");
    };
    bytes
}

#[test]
fn canonical_structure_reports_short_parity_after_an_intermediate_index() {
    use purrdf_gts::v2::{CanonicalStructureCheck, CanonicalStructureDifference, FrameType};

    let fixture = &canonical_sample();
    let source = second(fixture);
    let index = source
        .frame_wire
        .iter()
        .find(|frame| frame.frame_type == Some(FrameType::Index as u64))
        .unwrap();
    let parity = source
        .frame_wire
        .iter()
        .find(|frame| frame.frame_type == Some(FrameType::Parity as u64))
        .unwrap();
    let item = Item::first(&fixture[index.offset..]).unwrap().unwrap();
    let frame = item.frame().unwrap().unwrap();
    let identifier = frame.field(FrameField::Identifier)[2..].try_into().unwrap();
    let mut bytes = fixture.clone();
    bytes.extend_from_slice(item.bytes());
    relink_frame(&mut bytes[fixture.len()..], identifier);
    let graph = second(&bytes);
    assert_eq!(graph.index_checks.len(), 2);
    assert!(!graph.index_checks[1].prefix.as_ref().unwrap().head_matches);
    let report = graph
        .label_read(
            Limit::new(0),
            &mut LabellingCapacity::new(u64::MAX, u64::MAX),
        )
        .unwrap();
    assert_eq!(
        report.segments[0].canonical.structure,
        CanonicalStructureCheck::Failed {
            offset: parity.offset,
            position: parity.position,
            difference: CanonicalStructureDifference::FrameSequence,
        }
    );
}

#[test]
fn canonical_structure_reports_a_healed_ordinary_identifier() {
    use purrdf_gts::v2::{CanonicalStructureCheck, CanonicalStructureDifference, FrameType};

    let fixture = &canonical_sample();
    let source = second(fixture);
    let terms = source
        .frame_wire
        .iter()
        .find(|frame| frame.frame_type == Some(FrameType::Terms as u64))
        .unwrap();
    let item = Item::first(&fixture[terms.offset..]).unwrap().unwrap();
    let frame = item.frame().unwrap().unwrap();
    let field = frame.field(FrameField::Identifier);
    let last_byte = field.as_ptr().addr() - fixture.as_ptr().addr() + field.len() - 1;
    let mut damaged = fixture.clone();
    damaged[last_byte] ^= 1;
    let graph = second(&damaged);
    assert!(graph.frame_wire.iter().any(|frame| {
        frame.offset == terms.offset
            && frame.link == LinkState::Healed
            && frame.payload == PayloadOutcome::Verified
    }));
    let report = graph
        .label_read(
            Limit::new(0),
            &mut LabellingCapacity::new(u64::MAX, u64::MAX),
        )
        .unwrap();
    assert_eq!(
        report.segments[0].canonical.structure,
        CanonicalStructureCheck::Failed {
            offset: terms.offset,
            position: terms.position,
            difference: CanonicalStructureDifference::Terms,
        }
    );
}

#[test]
fn canonical_structure_counts_only_segment_items_when_the_file_ends_torn() {
    use purrdf_gts::v2::{CanonicalStructureCheck, CanonicalStructureDifference};

    let fixture = &canonical_sample();
    let mut bytes = [fixture.as_slice(), fixture.as_slice()].concat();
    let end = bytes.len();
    bytes.push(0x82);
    let read = |bytes| {
        let graph = second(bytes);
        assert_eq!(graph.end, FileEnd::Torn);
        let extents: Vec<_> = graph.segment_extents().collect();
        assert_eq!(extents[0], (0, 0..fixture.len()));
        assert_eq!(extents[1].0, 1);
        assert_eq!(extents[1].1.start, fixture.len());
        assert!(extents[1].1.end < bytes.len());
        graph
            .label_read(
                Limit::new(0),
                &mut LabellingCapacity::new(u64::MAX, u64::MAX),
            )
            .unwrap()
    };
    let report = read(&bytes);
    let [first, second] = report.segments.as_slice() else {
        panic!("the complete openers delimit two segments");
    };
    assert_eq!(first.canonical.structure, CanonicalStructureCheck::Verified);
    assert_eq!(
        second.canonical.structure,
        CanonicalStructureCheck::Verified
    );

    let truncated = read(&bytes[..end - 1]);
    let missing_locator = end - 11;
    assert!(
        matches!(truncated.segments[1].canonical.structure, CanonicalStructureCheck::Failed {
        offset, difference: CanonicalStructureDifference::FrameSequence, ..
    } if offset == missing_locator)
    );
}

#[test]
fn canonical_structure_keeps_complete_items_that_contain_a_resync() {
    use purrdf_gts::v2::{CanonicalStructureCheck, CanonicalStructureDifference, FrameType};

    let intact = &canonical_sample();
    let graph = second(intact);
    let parity = graph.frame_wire.last().unwrap();
    assert_eq!(parity.frame_type, Some(FrameType::Parity as u64));
    let parity_end = parity.offset + parity.length;
    let mut input = intact[..parity_end].to_vec();
    let start = parity.offset + 200;
    let opener = resync_opener_at(u16::try_from(start).unwrap());
    let end = start + opener.len();
    input[start..end].copy_from_slice(&opener);
    input[end] = 0xff;
    input.push(0xff);
    let graph = second(&input);
    assert_eq!(graph.resynchronizations[0].offset, start);
    assert!(graph.frame_wire.iter().any(|frame| frame.segment == 0
        && frame.offset == parity.offset
        && frame.length == parity.length));
    let report = graph
        .label_read(
            Limit::new(0),
            &mut LabellingCapacity::new(u64::MAX, u64::MAX),
        )
        .unwrap();
    assert_eq!(
        report.segments[0].canonical.structure,
        CanonicalStructureCheck::Failed {
            position: parity.position + 1,
            offset: parity_end,
            difference: CanonicalStructureDifference::FrameSequence,
        }
    );

    let mut input = intact[..parity_end].to_vec();
    // The first four octets of the resync are the offsets list's sole length.
    input.extend_from_slice(&[0x82, 0x04, 0x81, 0x1a]);
    let start = input.len();
    input.extend_from_slice(&resync_opener_at(u16::try_from(start).unwrap()));
    let graph = second(&input);
    assert_eq!(graph.resynchronizations[0].offset, start);
    assert!(graph.index_storage_findings.iter().any(|finding| {
        finding.offset == parity_end && finding.item == IndexStorageItem::Offsets
    }));
    let report = graph
        .label_read(
            Limit::new(0),
            &mut LabellingCapacity::new(u64::MAX, u64::MAX),
        )
        .unwrap();
    assert_eq!(
        report.segments[0].canonical.structure,
        CanonicalStructureCheck::Failed {
            position: parity.position + 2,
            offset: start + 4,
            difference: CanonicalStructureDifference::FrameSequence,
        }
    );
}

#[test]
fn canonical_structure_counts_a_dropped_binding_at_its_frame() {
    use purrdf_gts::v2::{
        CanonicalForm, CanonicalStructureCheck, CanonicalStructureDifference, FrameType,
    };

    let source = include_bytes!("../fixtures/v2/P3/bindings-forward-reference.bin");
    let original = second(source);
    let mut bytes = Vec::new();
    write_header(&mut bytes, None, Some(CanonicalForm::V1), None).unwrap();
    let header = Header::decode(Item::first(&bytes).unwrap().unwrap()).unwrap();
    let mut predecessor = header.identifier().unwrap();
    let mut binding_offset = 0;
    for kind in [FrameType::Terms, FrameType::Bindings] {
        let frame = original
            .frame_wire
            .iter()
            .find(|frame| frame.frame_type == Some(kind as u64))
            .unwrap();
        let at = bytes.len();
        bytes.extend_from_slice(&source[frame.offset..frame.offset + frame.length]);
        predecessor = relink_frame(&mut bytes[at..], &predecessor);
        if kind == FrameType::Bindings {
            binding_offset = at;
        }
    }
    let graph = second(&bytes);
    assert!(graph.reference_findings[0].forward_reference);
    assert!(
        graph
            .frame_fold_findings(0, 2)
            .unwrap()
            .eq([fixture_v2::FrameRecordFinding::ForwardReference])
    );
    let report = graph
        .label_read(
            Limit::new(0),
            &mut LabellingCapacity::new(u64::MAX, u64::MAX),
        )
        .unwrap();
    assert_eq!(
        report.segments[0].canonical.structure,
        CanonicalStructureCheck::Failed {
            position: 2,
            offset: binding_offset,
            difference: CanonicalStructureDifference::Bindings,
        }
    );
}

#[test]
fn canonical_structure_counts_an_unreferenced_packed_chunk_before_a_bad_commit() {
    use purrdf_gts::v2::{CanonicalForm, CanonicalStructureCheck, CanonicalStructureDifference};

    let source = include_bytes!("../fixtures/v2/P4/pack-compressed.one-frame.bin");
    let mut bytes = Vec::new();
    write_header(&mut bytes, None, Some(CanonicalForm::V1), None).unwrap();
    let pack_offset = bytes.len();
    let header = Header::decode(Item::first(&bytes).unwrap().unwrap()).unwrap();
    let predecessor = header.identifier().unwrap();
    let original_header = Item::first(source).unwrap().unwrap().bytes().len();
    bytes.extend_from_slice(&source[original_header..]);
    let pack = Item::first(&bytes[pack_offset..]).unwrap().unwrap();
    let commit_offset = pack_offset + pack.bytes().len();
    let pack_id = relink_frame(&mut bytes[pack_offset..commit_offset], &predecessor);
    relink_frame(&mut bytes[commit_offset..], &pack_id);

    let graph = second(&bytes);
    assert_eq!(graph.invalid_commits[0].0, commit_offset);
    let first = graph
        .frame_wire
        .iter()
        .find(|wire| wire.offset == pack_offset)
        .unwrap();
    let commit = graph
        .frame_wire
        .iter()
        .find(|wire| wire.offset == commit_offset)
        .unwrap();
    assert!(
        graph
            .frame_commit_findings(first.segment, first.position)
            .unwrap()
            .eq([fixture_v2::FrameRecordFinding::UncommittedTail(2)])
    );
    assert!(
        graph
            .frame_commit_findings(commit.segment, commit.position)
            .unwrap()
            .eq([fixture_v2::FrameRecordFinding::CommitRootMismatch])
    );
    let [unit] = graph.unreferenced_units.as_slice() else {
        panic!("the folded pack has one unreferenced member");
    };
    assert_eq!((unit.offset, unit.member), (pack_offset, Some(0)));
    let limited = second_at_capacity(
        &bytes,
        ReadCapacity {
            items: 2,
            ..ReadCapacity::default()
        },
    );
    assert_eq!(limited.item_refusal.unwrap().offset, commit_offset);
    let extents: Vec<_> = limited.segments_with_extents().collect();
    let [extent] = extents.as_slice() else {
        panic!("the readable segment survives the item cutoff");
    };
    assert_eq!(extent.ordinal, 0);
    assert_eq!(extent.bytes, 0..commit_offset);
    assert!(matches!(
        extent.opener,
        Some(fixture_v2::forward::OpenerState::Readable { .. })
    ));
    assert_eq!(limited.unreferenced_units, [*unit]);
    let report = graph
        .label_read(
            Limit::new(0),
            &mut LabellingCapacity::new(u64::MAX, u64::MAX),
        )
        .unwrap();
    assert_eq!(
        report.segments[0].canonical.structure,
        CanonicalStructureCheck::Failed {
            position: 1,
            offset: pack_offset,
            difference: CanonicalStructureDifference::BlobRegion,
        }
    );
}

#[test]
fn canonical_labelling_accepts_automorphisms_and_locates_label_and_digest_differences() {
    use purrdf_gts::v2::{CanonicalLabellingCheck, CanonicalLabellingDifference, FrameType};

    let check = |graph: &RdfGraph<'_>| {
        let report = graph
            .label_read(
                Limit::new(0),
                &mut LabellingCapacity::new(u64::MAX, u64::MAX),
            )
            .unwrap();
        assert_eq!(report.segments.len(), 1);
        report.segments[0].canonical.labelling
    };
    let automorphic = second(include_bytes!(
        "../fixtures/v2/P7/canonical__labels-automorphic.bin"
    ));
    assert_eq!(check(&automorphic), CanonicalLabellingCheck::Verified);

    let labels = include_bytes!(
        "../fixtures/v2/P7/canonical__check__first-difference__labelling.label-of-no-position.bin"
    );
    let digest = include_bytes!(
        "../fixtures/v2/P7/canonical__check__first-difference__content_digest.digest-of-zeros.bin"
    );
    for (fixture, frame_type, reason) in [
        (
            labels.as_slice(),
            FrameType::Terms,
            CanonicalLabellingDifference::BlankLabels,
        ),
        (
            digest.as_slice(),
            FrameType::Index,
            CanonicalLabellingDifference::ContentDigest,
        ),
    ] {
        let graph = second(fixture);
        let frame = graph
            .frame_wire
            .iter()
            .find(|frame| frame.frame_type == Some(frame_type as u64))
            .unwrap();
        assert_eq!(
            check(&graph),
            CanonicalLabellingCheck::Failed {
                offset: frame.offset,
                position: frame.position,
                difference: reason,
            }
        );
    }
}

#[test]
fn canonical_labelling_observes_claim_and_capacity_before_comparing() {
    use purrdf_gts::v2::{
        CanonicalLabellingCheck::Unchecked, CanonicalLabellingUnchecked, CanonicalStorageCheck,
        CanonicalStructureCheck,
    };

    let not_claimed = include_bytes!("../fixtures/v2/P7/canonical__check__not-claimed.bin");
    let index = include_bytes!("../fixtures/v2/P7/canonical__check__index-above-capacity.bin");
    let refused = include_bytes!("../fixtures/v2/P7/canonical__check__refused.bin");
    let mut small = ReadCapacity::default();
    small.payload.decoded_bytes_per_frame = 203;
    for (graph, expected, structure, storage, expected_wire) in [
        (
            second(not_claimed),
            CanonicalLabellingUnchecked::NotClaimed,
            CanonicalStructureCheck::NotClaimed,
            CanonicalStorageCheck::NotClaimed,
            "85f48202058202058202058101",
        ),
        (
            second_at_capacity(index, small),
            CanonicalLabellingUnchecked::ExceedsCapacity,
            CanonicalStructureCheck::ExceedsCapacity,
            CanonicalStorageCheck::ExceedsCapacity,
            "85f58202028202028202028101",
        ),
        (
            second(refused),
            CanonicalLabellingUnchecked::LabellingRefused,
            // The registry 1 opener matches the historical construction.
            // The first terms frame stores its dictionary out of order.
            CanonicalStructureCheck::Failed {
                offset: 12,
                position: 1,
                difference: purrdf_gts::v2::CanonicalStructureDifference::Terms,
            },
            CanonicalStorageCheck::EncoderNotHeld,
            "85f581038202038202048202820301",
        ),
    ] {
        let report = graph
            .label_read(
                Limit::new(0),
                &mut LabellingCapacity::new(u64::MAX, u64::MAX),
            )
            .unwrap();
        let canonical = report.segments[0].canonical;
        assert_eq!(canonical.labelling, Unchecked(expected));
        assert_eq!(canonical.structure, structure);
        assert_eq!(canonical.storage, storage);
        let mut wire = Vec::new();
        canonical.write_read_result(&mut wire).unwrap();
        assert_eq!(wire, purrdf_hash::hex::decode(expected_wire).unwrap());
    }
}

#[test]
fn canonical_labelling_skips_an_index_after_the_fold_stops() {
    use purrdf_gts::v2::{CanonicalForm, CanonicalLabellingCheck};

    let fixture = include_bytes!("../fixtures/v2/P5/index-after-stop.exact.bin");
    let opener = Item::first(fixture).unwrap().unwrap();
    let mut rest = &fixture[opener.bytes().len()..];
    let mut bytes = Vec::new();
    write_header(&mut bytes, None, Some(CanonicalForm::V1), None).unwrap();
    bytes[3] = 4; // A future registry permits the unknown critical frame type.
    let mut predecessor = Header::decode(Item::first(&bytes).unwrap().unwrap())
        .unwrap()
        .identifier()
        .unwrap();
    while let Some(item) = Item::first(rest).unwrap() {
        let at = bytes.len();
        bytes.extend_from_slice(item.bytes());
        predecessor = relink_frame(&mut bytes[at..], &predecessor);
        rest = &rest[item.bytes().len()..];
    }
    let mut capacity = ReadCapacity::default();
    capacity.payload.decoded_bytes_per_frame = 14;
    let graph = second_at_capacity(&bytes, capacity);
    let [index] = graph.index_checks.as_slice() else {
        panic!("the reader retains the stopped index's independent check");
    };
    assert!(graph.stopped_frames.contains(&index.offset));
    assert!(matches!(
        index.prefix,
        Err(ReadFailure::PayloadRefusal(PayloadRefusal::DecodedSize(_)))
    ));
    let report = graph
        .label_read(
            Limit::new(0),
            &mut LabellingCapacity::new(u64::MAX, u64::MAX),
        )
        .unwrap();
    assert_eq!(
        report.segments[0].canonical.labelling,
        CanonicalLabellingCheck::Verified
    );
}

#[test]
fn compaction_binds_the_canonical_head_and_index_to_registry_three() {
    assert_compaction_head(&canonical_sample());
}

#[test]
fn stream_profile_does_not_change_canonical_item_order() {
    use purrdf_gts::v2::{
        CanonicalLabellingCheck, CanonicalStructureCheck, CompactionOutcome, FrameType, Profile,
        compact,
    };

    let input = sample_input();
    let source = second(&input);
    let summarize = |profile: Option<Profile>| {
        let mut capacity = LabellingCapacity::new(u64::MAX, u64::MAX);
        let limit = Limit::new(0);
        let output = compact(&source, profile, limit, &mut capacity, Vec::new()).unwrap();
        let CompactionOutcome::Written(bytes) = output.outcome else {
            panic!("the canonical construction fold admits compaction");
        };
        let header = Header::decode(Item::first(&bytes).unwrap().unwrap()).unwrap();
        assert_eq!(header.registry_version().get(), 3);
        assert_eq!(
            header.profile().map(NonZeroU64::get),
            profile.map(|code| code as u64)
        );
        let graph = second(&bytes);
        assert_eq!(graph.invalid_commits, []);
        assert_eq!(graph.profile_violations, []);
        let report = graph
            .label_read(limit, &mut LabellingCapacity::new(u64::MAX, u64::MAX))
            .unwrap();
        assert_eq!(
            report.segments[0].canonical.structure,
            CanonicalStructureCheck::Verified
        );
        assert_eq!(
            report.segments[0].canonical.labelling,
            CanonicalLabellingCheck::Verified
        );
        let digest = report.file.unwrap().unwrap().content_digest.unwrap();
        let frames: Vec<_> = graph
            .frame_wire
            .iter()
            .map(|frame| (frame.position, frame.frame_type.unwrap()))
            .collect();
        let kinds = frames.iter().map(|&(_, kind)| kind).collect::<Vec<_>>();
        assert_eq!(
            kinds
                .iter()
                .filter(|&&kind| kind == FrameType::Commit as u64)
                .count(),
            1
        );
        assert!(kinds.ends_with(&[FrameType::Index as u64, FrameType::Parity as u64]));
        (header.registry_version(), frames, digest)
    };
    assert_eq!(summarize(None), summarize(Some(Profile::Stream)));
}

#[test]
fn compaction_externalizes_values_at_the_frozen_storage_thresholds() {
    for fixture in [
        include_bytes!(
            "../fixtures/v2/P7/canonical__constants__threshold.octets-524287.output.bin"
        )
        .as_slice(),
        include_bytes!(
            "../fixtures/v2/P7/canonical__constants__threshold.octets-524288.output.bin"
        )
        .as_slice(),
        include_bytes!(
            "../fixtures/v2/P7/canonical__constants__threshold.language-1048575.output.bin"
        )
        .as_slice(),
        include_bytes!(
            "../fixtures/v2/P7/canonical__constants__threshold.language-1048576.output.bin"
        )
        .as_slice(),
    ] {
        assert_compaction_head(fixture);
    }
}

fn assert_compaction_head(fixture: &[u8]) {
    use purrdf_gts::v2::{CanonicalStructureCheck, CompactionOutcome, FrameType, compact};

    let input = compaction_input(fixture);
    let source = second(&input);
    let report = compact(
        &source,
        None,
        Limit::new(0),
        &mut LabellingCapacity::new(u64::MAX, u64::MAX),
        Vec::new(),
    )
    .unwrap();
    let CompactionOutcome::Written(bytes) = report.outcome else {
        panic!("the registry 3 fold admits compaction");
    };
    let graph = second(&bytes);
    let header = Header::decode(Item::first(&bytes).unwrap().unwrap()).unwrap();
    assert_eq!(header.registry_version().get(), 3);
    // Canonical thresholds fix the content frame sequence. Their payloads
    // survive compaction, while commit, index and parity cover the new chain.
    let payloads = |bytes: &[u8], graph: &RdfGraph<'_>| {
        graph
            .frame_wire
            .iter()
            .filter_map(|wire| {
                let kind = wire.frame_type.unwrap();
                if [FrameType::Commit, FrameType::Index, FrameType::Parity]
                    .iter()
                    .any(|&t| t as u64 == kind)
                {
                    return None;
                }
                let item = Item::first(&bytes[wire.offset..]).unwrap().unwrap();
                let frame = item.frame().unwrap().unwrap();
                Some((kind, frame.field(FrameField::PayloadDigest).to_vec()))
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        payloads(&bytes, &graph),
        payloads(fixture, &second(fixture))
    );
    assert_eq!(graph.invalid_commits, []);
    assert!(graph.frame_failures.is_empty());
    assert_eq!(graph.parity_findings, []);
    assert_eq!(graph.index_storage_findings, []);
    let report = graph
        .label_read(
            Limit::new(0),
            &mut LabellingCapacity::new(u64::MAX, u64::MAX),
        )
        .unwrap();
    assert_eq!(
        report.segments[0].canonical.structure,
        CanonicalStructureCheck::Verified
    );
    let claims = report.segments[0].closing_index.unwrap();
    assert!(claims.statistics_match && claims.content_digest_matches);
}

#[test]
fn compaction_checks_formed_capacity_before_held_rows_and_keeps_stopped_sinks_empty() {
    use purrdf_gts::v2::{CompactionOutcome, CompactionStop, compact};

    let formed = &registry::linked_segment(
        include_bytes!("../fixtures/v2/P7/canonical__compaction__formed-refused.bin"),
        3,
    );
    let missing = &registry::linked_segment(
        include_bytes!("../fixtures/v2/P7/canonical__compaction__missing-unit.bin"),
        3,
    );
    let mut sink = Vec::new();
    let mut capacity = LabellingCapacity::new(u64::MAX, u64::MAX);
    let source = second_at_capacity(
        formed,
        ReadCapacity {
            formed_bytes: 8,
            ..ReadCapacity::default()
        },
    );
    assert!(matches!(
        compact(&source, None, Limit::new(0), &mut capacity, &mut sink)
            .unwrap()
            .outcome,
        CompactionOutcome::Stopped(CompactionStop::TotalFormed { total, offset })
        if total > 8 && source.frame_failures.iter().any(|frame| frame.offset == offset && matches!(frame.failure,ReadFailure::Content(purrdf_gts::v2::ContentError::FormedCapacity(count)) if count == total))
    ));
    assert_eq!(sink, [] as [u8; 0]);
    let missing_graph = second(missing);
    assert!(matches!(
        compact(
            &missing_graph,
            None,
            Limit::new(0),
            &mut capacity,
            &mut sink
        )
        .unwrap()
        .outcome,
        CompactionOutcome::Stopped(CompactionStop::MissingChunk(name)) if missing_graph.blob_set.iter().any(|entry| entry.present && entry.name == name)
    ));
    assert_eq!(sink, [] as [u8; 0]);
    assert!(matches!(
        compact(
            &second(formed),
            None,
            Limit::new(0),
            &mut capacity,
            &mut sink
        )
        .unwrap()
        .outcome,
        CompactionOutcome::Written(_)
    ));
}

#[test]
fn indexed_writer_places_full_parity_before_rows_and_short_parity_after_index() {
    use purrdf_gts::v2::FrameType::{Commit, Index, Parity, Quads, Terms};

    let mut fold = RdfFold::default();
    let subject = fold
        .intern_term(Term::Iri("https://example.org/s".into()))
        .unwrap();
    let predicate = fold
        .intern_term(Term::Iri("https://example.org/p".into()))
        .unwrap();
    let object = fold
        .intern_term(Term::Language {
            lexical: "x".repeat(4 * 1024 * 1024).into(),
            language: "en".into(),
            direction: None,
        })
        .unwrap();
    fold.add_line(Line::Quad([subject, predicate, object], None))
        .unwrap();
    let bytes = write_indexed_rdf_segment(
        &fold,
        Limit::new(0),
        &mut LabellingCapacity::new(1, u64::MAX),
        Vec::new(),
    )
    .unwrap();
    let graph = second(&bytes);
    let types: Vec<_> = graph
        .frame_wire
        .iter()
        .map(|frame| frame.frame_type)
        .collect();
    assert_eq!(
        types,
        [Terms, Parity, Quads, Commit, Index, Parity].map(|kind| Some(kind as u64))
    );
    assert_eq!(graph.parity_findings, []);
    assert_eq!(graph.index_storage_findings, []);
}

#[test]
fn closing_indexes_compare_digest_and_statistics_independently() {
    use purrdf_lex::cbor::{self, Value};

    let bad_statistics = include_bytes!("../fixtures/v2/P5/index-each-claim.statistics-lines.bin");
    let index_offset = second(bad_statistics).index_checks[0].offset;
    let item = Item::first(&bad_statistics[index_offset..])
        .unwrap()
        .unwrap();
    let frame = item.frame().unwrap().unwrap();
    let payload = head::read_bytes(&mut frame.field(FrameField::Payload)).unwrap();
    let payload_at = payload.as_ptr().addr() - bad_statistics.as_ptr().addr();
    let digest_field = frame.field(FrameField::PayloadDigest);
    let digest_end =
        digest_field.as_ptr().addr() - bad_statistics.as_ptr().addr() + digest_field.len();
    let content = frame.field(FrameField::Content);
    let predecessor = content[content.len() - 32..].try_into().unwrap();
    let mut two_directory_errors = bad_statistics[..index_offset + item.bytes().len()].to_vec();
    assert_eq!(&payload[..5], &[0x86, 0x84, 0x82, 1, 1]);
    two_directory_errors[payload_at + 3] = fixture_v2::FrameType::ReifierBindings as u8;
    let digest = purrdf_hash::blake3::derive_key(
        "gts2 payload",
        &two_directory_errors[payload_at..payload_at + payload.len()],
    );
    two_directory_errors[digest_end - 32..digest_end].copy_from_slice(&digest);
    relink_frame(&mut two_directory_errors[index_offset..], predecessor);

    let cases: &[(&[u8], bool, bool, bool)] = &[
        (
            include_bytes!("../fixtures/v2/P5/index-each-claim.content_digest.bin"),
            true,
            false,
            true,
        ),
        (bad_statistics, false, true, true),
        (
            include_bytes!("../fixtures/v2/P5/index-each-claim.statistics-records.bin"),
            false,
            true,
            true,
        ),
        (&two_directory_errors, false, true, false),
    ];
    for &(bytes, statistics_match, content_digest_matches, type_runs_match) in cases {
        let mut limits = ReadLimits::default();
        limits.labelling = Some(fixture_v2::ReadLabellingLimits::default());
        let ReadGraph::Second(graph) = read_with_limits(bytes, limits).unwrap() else {
            panic!("fixture uses generation 2");
        };
        let report = graph.read_labelling().unwrap();
        let comparison = report.segments[0].closing_index.unwrap();
        assert_eq!(
            (
                comparison.statistics_match,
                comparison.content_digest_matches
            ),
            (statistics_match, content_digest_matches),
        );
        assert_eq!(comparison.offset, graph.index_checks[0].offset);
        assert_eq!(
            graph.index_checks[0]
                .prefix
                .as_ref()
                .unwrap()
                .type_runs_match,
            type_runs_match
        );
        let wire = graph
            .frame_wire
            .iter()
            .find(|wire| wire.offset == comparison.offset)
            .unwrap();
        let mut bytes = Vec::new();
        graph
            .write_frame_read_result(wire.segment, wire.position, &mut bytes)
            .unwrap();
        let record = cbor::decode_deterministic(&bytes, cbor::Limits::default()).unwrap();
        let present = |n: u64| Value::Array(vec![2_u64.into(), n.into()]);
        let absent = || Value::Array(vec![1_u64.into()]);
        let finding = Value::Array(vec![
            18_u64.into(),
            present(if statistics_match { 20 } else { 22 }),
            absent(),
            present(wire.position as u64),
            absent(),
            absent(),
            absent(),
        ]);
        assert_eq!(
            record.as_array().unwrap()[10]
                .as_array()
                .unwrap()
                .as_slice(),
            &[finding]
        );
    }
}

#[test]
fn closing_index_checks_the_absence_of_a_digest_for_held_content() {
    for (bytes, matches) in [
        (
            include_bytes!("../fixtures/v2/P5/index-digest-absent.absent.bin").as_slice(),
            true,
        ),
        (
            include_bytes!("../fixtures/v2/P5/index-digest-absent.present.bin").as_slice(),
            false,
        ),
    ] {
        let graph = second(bytes);
        let report = graph
            .label_read(
                Limit::new(0),
                &mut LabellingCapacity::new(u64::MAX, u64::MAX),
            )
            .unwrap();
        let segment = &report.segments[0];
        assert_eq!(*segment.content_digest.as_ref().unwrap(), None);
        let check = segment.closing_index.unwrap();
        assert!(
            check.statistics_match,
            "held quads do not count by predicate"
        );
        assert_eq!(check.content_digest_matches, matches);
    }
}

#[test]
fn broken_ordinary_parity_does_not_block_closing_index_comparisons() {
    let fixture = include_bytes!("../fixtures/v2/P5/parity-wrong-transparent.bin");
    let graph = second(fixture);
    let parity = graph.frame_wire.last().unwrap();
    let end = parity.offset + parity.length;
    let item = Item::first(&fixture[parity.offset..end]).unwrap().unwrap();
    let envelope = item.frame().unwrap().unwrap();
    let identifier = end - envelope.field(FrameField::Signatures).len() - 32;
    let mut bytes = fixture[..end].to_vec();
    bytes[identifier] ^= 1;
    let predecessor = bytes[identifier..identifier + 32].try_into().unwrap();

    let index_offset = graph.index_checks[0].offset;
    let index = Item::first(&fixture[index_offset..]).unwrap().unwrap();
    let mut closing = index.bytes().to_vec();
    relink_frame(&mut closing, &predecessor);
    bytes.extend_from_slice(&closing);

    let graph = second(&bytes);
    let before_index = &graph.frame_wire[graph.frame_wire.len() - 2];
    assert_eq!(before_index.offset, parity.offset);
    assert_eq!(before_index.link, LinkState::Broken);
    let report = graph
        .label_read(
            Limit::new(0),
            &mut LabellingCapacity::new(u64::MAX, u64::MAX),
        )
        .unwrap();
    let check = report.segments[0].closing_index.unwrap();
    assert_eq!(check.offset, end);
    assert!(check.statistics_match);
    assert!(check.content_digest_matches);
}

#[test]
fn index_fold_claims_stay_uncompared_without_an_eligible_own_fold() {
    let mut narrow = ReadCapacity::default();
    narrow.payload.decoded_bytes_per_frame = 150;
    let cases = [
        (
            include_bytes!("../fixtures/v2/P5/index-nonterminal-claims.bin").as_slice(),
            ReadCapacity::default(),
            false,
        ),
        (
            include_bytes!("../fixtures/v2/P5/index-last-unfolded.bin").as_slice(),
            narrow,
            false,
        ),
        (
            include_bytes!("../fixtures/v2/P5/index-labelling-refused.bin").as_slice(),
            ReadCapacity::default(),
            true,
        ),
    ];
    for (bytes, read_capacity, refused) in cases {
        let graph = second_at_capacity(bytes, read_capacity);
        assert!(graph.index_checks.iter().all(|index| index.prefix.is_ok()));
        assert!(!graph.index_checks.is_empty());
        let report = graph
            .label_read(
                Limit::new(0),
                &mut LabellingCapacity::new(u64::MAX, u64::MAX),
            )
            .unwrap();
        assert_eq!(report.segments[0].closing_index, None);
        assert_eq!(report.segments[0].content_digest.is_err(), refused);
    }
}

#[test]
fn the_item_limit_retains_canonical_claims_without_forming_a_fold() {
    use purrdf_gts::v2::{
        CanonicalLabellingCheck, CanonicalLabellingUnchecked, CanonicalStorageCheck,
        CanonicalStructureCheck,
    };

    let bytes = &canonical_sample();
    let preceding = SegmentWriter::new(Vec::new()).unwrap().into_inner();
    let mut unreadable = preceding.clone();
    unreadable[0] = 0x88;
    unreadable.push(0xf6);
    let joined = [&unreadable, preceding.as_slice(), bytes.as_slice()].concat();
    let limits = ReadCapacity {
        items: 3,
        ..ReadCapacity::default()
    };
    let stopped = second_at_capacity(&joined, limits);
    assert_eq!(stopped.end, FileEnd::NotRead);
    assert_eq!(stopped.labelling_size(), None);
    let mut budget = LabellingCapacity::new(u64::MAX, u64::MAX);
    let report = stopped.label_read(Limit::new(0), &mut budget).unwrap();
    assert_eq!(budget.total(), 0);
    assert!(report.file.unwrap().is_none());
    let [unreadable, unclaimed, claimed] = report.segments.as_slice() else {
        panic!("all three openers were observed before the item limit");
    };
    for (ordinal, segment) in [unreadable, unclaimed, claimed].into_iter().enumerate() {
        assert_eq!(segment.segment, ordinal as u64);
        assert!(matches!(segment.content_digest, Ok(None)));
        assert_eq!(segment.closing_index, None);
        assert_eq!(segment.canonical.first_difference, None);
    }
    assert!(!unreadable.canonical.claimed);
    assert_eq!(unreadable.canonical, unclaimed.canonical);
    assert_eq!(
        unclaimed.canonical.structure,
        CanonicalStructureCheck::NotClaimed
    );
    assert!(claimed.canonical.claimed);
    assert_eq!(
        claimed.canonical.structure,
        CanonicalStructureCheck::ExceedsCapacity
    );
    assert_eq!(
        claimed.canonical.labelling,
        CanonicalLabellingCheck::Unchecked(CanonicalLabellingUnchecked::ExceedsCapacity)
    );
    assert_eq!(
        claimed.canonical.storage,
        CanonicalStorageCheck::ExceedsCapacity
    );

    let mut whole = ReadLimits::default();
    whole.labelling = Some(fixture_v2::ReadLabellingLimits::default());
    let ReadGraph::Second(mut graph) = read_with_limits(&joined, whole).unwrap() else {
        panic!("expected the readable segments");
    };
    // A bad sibling prevents file admission but cannot suppress comparison
    // on a readable claim. An encoder failure publishes no partial verdict.
    assert!(graph.require_current_registry().is_err());
    let error = graph
        .check_reference_storage(|_| Err(std::io::ErrorKind::Interrupted.into()))
        .unwrap_err();
    assert!(
        matches!(error, fixture_v2::ReadLabellingError::CanonicalStorage(cause)
        if cause.kind() == std::io::ErrorKind::Interrupted)
    );
    let complete = graph.read_labelling().unwrap();
    assert!(complete.file.as_ref().unwrap().is_some());
    assert_eq!(
        complete.segments[2].canonical.storage,
        CanonicalStorageCheck::EncoderNotHeld
    );
    assert_eq!(complete.segments[0].canonical, unreadable.canonical);
    assert_eq!(
        complete.segments[2].canonical.structure,
        CanonicalStructureCheck::Verified
    );

    // Historical comparison still visits every eligible payload. The
    // header difference cannot hide the supplied encoder's failure.
    let historical = include_bytes!(
        "../fixtures/v2/P7/canonical__check__first-difference__header.registry-version-two.bin"
    );
    let ReadGraph::Second(mut graph) = read_with_limits(historical, whole).unwrap() else {
        panic!("historical claim")
    };
    assert!(graph.require_current_registry().is_err());
    let error = graph
        .check_reference_storage(|_| Err(std::io::ErrorKind::Interrupted.into()))
        .unwrap_err();
    assert!(
        matches!(error, fixture_v2::ReadLabellingError::CanonicalStorage(cause) if cause.kind()==std::io::ErrorKind::Interrupted)
    );
    assert_eq!(
        graph.read_labelling().unwrap().segments[0]
            .canonical
            .storage,
        CanonicalStorageCheck::EncoderNotHeld
    );

    // A future registry has no reference storage verdict in this reader.
    let foreign = registry::linked_segment(bytes, 4);
    let ReadGraph::Second(mut graph) = read_with_limits(&foreign, whole).unwrap() else {
        panic!("expected the canonical claim");
    };
    let error = graph
        .check_reference_storage(|_| panic!("registry admission precedes encoding"))
        .unwrap_err();
    assert!(matches!(
        error,
        fixture_v2::ReadLabellingError::Segment(fixture_v2::ReadError {
            offset: 0,
            failure: ReadFailure::Registry(4)
        })
    ));
    assert_eq!(
        graph.read_labelling().unwrap().segments[0]
            .canonical
            .storage,
        CanonicalStorageCheck::EncoderNotHeld
    );
}

#[test]
fn whole_read_returns_the_requested_canonical_report() {
    use purrdf_gts::v2::{CanonicalLabellingCheck, CanonicalStructureCheck, ReadLabellingLimits};

    let bytes = &canonical_sample();
    let mut limits = ReadLimits::default();
    limits.labelling = Some(ReadLabellingLimits::default());
    let ReadGraph::Second(graph) = read_with_limits(bytes, limits).unwrap() else {
        panic!("the fixture opens a generation 2 file");
    };
    let report = graph.read_labelling().unwrap();
    let [segment] = report.segments.as_slice() else {
        panic!("the fixture holds one complete segment");
    };
    assert_eq!(
        segment.canonical.structure,
        CanonicalStructureCheck::Verified
    );
    assert_eq!(
        segment.canonical.labelling,
        CanonicalLabellingCheck::Verified
    );
    let file = report.file.as_ref().unwrap().as_ref().unwrap();
    assert!(file.content_digest.is_some());
    assert_eq!(
        *segment.content_digest.as_ref().unwrap(),
        file.content_digest
    );

    limits.second_generation.items = 1;
    let ReadGraph::Second(mut graph) = read_with_limits(bytes, limits).unwrap() else {
        panic!("the claimed segment's opener fits the item limit");
    };
    graph
        .check_reference_storage(|_| panic!("item limit precedes storage"))
        .unwrap();
    let report = graph.read_labelling().unwrap();
    assert_eq!(
        report.segments[0].canonical.storage,
        fixture_v2::CanonicalStorageCheck::ExceedsCapacity
    );
    assert!(matches!(report.file, Ok(None)));
    assert_eq!(
        report.segments[0].canonical.structure,
        CanonicalStructureCheck::ExceedsCapacity
    );
}
