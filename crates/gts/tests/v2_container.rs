// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Whole-reader checks of archived container metadata and graph structure.

use purrdf_gts::v2::{
    ContainerCheck as Check, FrameField, FrameType, Item, PayloadOutcome, Profile, ProfileCheck,
    RdfGraph, ReadCapacity, ReadGraph, ReadLimits, RebuildState, SegmentWriter, read,
    read_with_limits,
};

macro_rules! vector {
    ($name:literal) => {
        include_bytes!(concat!(
            "fixtures/v2/PF-container/container-",
            $name,
            ".bin"
        ))
    };
}

type Finding = (u64, Check, Option<u64>);

fn second(result: ReadGraph<'_>) -> RdfGraph<'_> {
    let ReadGraph::Second(file) = result else {
        panic!("the frozen archive is generation 2");
    };
    file
}

fn container_findings(file: &RdfGraph<'_>) -> Vec<Finding> {
    file.profile_violations
        .iter()
        .filter_map(|finding| {
            let ProfileCheck::Container(check) = finding.check else {
                return None;
            };
            assert_eq!(
                (finding.position, finding.offset, finding.length),
                (None, None, None)
            );
            Some((finding.segment, check, finding.count))
        })
        .collect()
}

#[test]
fn frozen_container_structural_controls_preserve_counts_and_reporting_scope() {
    let cases: &[(&[u8], &[Finding])] = &[
        (vector!("pass-blank-graph"), &[]),
        (vector!("suppress"), &[(0, Check::SuppressFrame, Some(1))]),
        (
            vector!("checks-segment"),
            &[
                (0, Check::CanonicalClaim, None),
                (1, Check::GraphOrphan, Some(1)),
            ],
        ),
        (
            vector!("current-undefined-duplicate"),
            &[(0, Check::ObservationDuplicate, Some(2))],
        ),
        (
            vector!("current-undefined-two-exports"),
            &[(0, Check::ObservationProperties, Some(1))],
        ),
        (
            vector!("outside-root-mutual"),
            &[(0, Check::OutsideRoot, Some(2))],
        ),
        (vector!("graph-shared"), &[(0, Check::GraphShared, Some(2))]),
        (
            vector!("blank-graph-mentioned"),
            &[(0, Check::BlankShared, Some(1))],
        ),
        (vector!("octets-non-utf8"), &[]),
        (
            vector!("media-type-text"),
            &[(0, Check::ObservationProperties, Some(1))],
        ),
    ];
    for (source, expected) in cases {
        let file = second(read(source, ReadCapacity::default()).unwrap());
        assert_eq!(container_findings(&file), *expected);
        assert!(
            file.unchecked_profiles
                .iter()
                .all(|entry| entry.profile.get() != 6)
        );
        assert!(
            file.profile_capabilities
                .iter()
                .any(|entry| { entry.profile == Profile::Container && entry.checks == 17 })
        );
    }
}

#[test]
fn export_state_requires_the_observation_and_its_graph_at_the_naming_commit() {
    let cases: &[(&[u8], &[Finding])] = &[
        (
            vector!("late-content"),
            &[
                (0, Check::ObservationLate, Some(1)),
                (0, Check::GraphLate, Some(1)),
            ],
        ),
        (
            vector!("late-reifier"),
            &[(0, Check::ObservationLate, Some(1))],
        ),
        (
            vector!("late-empty-graph"),
            &[(0, Check::GraphLate, Some(1))],
        ),
    ];
    for (source, expected) in cases {
        let file = second(read(source, ReadCapacity::default()).unwrap());
        assert_eq!(container_findings(&file), *expected);
    }
}

#[test]
fn export_state_distinguishes_incomplete_blobs_from_budget_refusals() {
    let incomplete =
        second(read(vector!("blob-present-late-unit"), ReadCapacity::default()).unwrap());
    assert!(
        incomplete
            .rebuilds
            .iter()
            .any(|r| r.state == RebuildState::MissingUnit)
    );
    assert_eq!(
        container_findings(&incomplete),
        [(0, Check::BlobLate, Some(1))]
    );

    let rebuilt_limit = |source, limit| {
        let mut limits = ReadLimits::default();
        limits.second_generation.rebuilt_bytes = limit;
        second(read_with_limits(source, limits).unwrap())
    };
    let refused_cases: &[(&[u8], &[Finding])] = &[
        (
            vector!("blob-present-late-unit"),
            &[(0, Check::BlobLate, Some(1))],
        ),
        (vector!("blob-unchecked"), &[]),
    ];
    for &(source, expected) in refused_cases {
        let refused = rebuilt_limit(source, 10);
        assert!(
            refused
                .rebuilds
                .iter()
                .any(|r| matches!(r.state, RebuildState::Refused { .. }))
        );
        assert_eq!(container_findings(&refused), expected);
    }
    let complete = rebuilt_limit(vector!("blob-unchecked"), 11);
    assert!(
        complete
            .rebuilds
            .iter()
            .any(|r| r.state == RebuildState::Verified)
    );
    assert_eq!(container_findings(&complete), []);
}

#[test]
fn export_state_rejects_a_later_change_to_the_blob_entry() {
    let file = second(read(vector!("blob-entry-grows"), ReadCapacity::default()).unwrap());
    assert_eq!(file.blob_length_conflicts.len(), 1);
    assert_eq!(container_findings(&file), [(0, Check::BlobLate, Some(1))]);
}

#[test]
fn container_counts_suppression_even_when_the_body_does_not_fold() {
    let mut input = vector!("suppress").to_vec();
    let mut remaining = input.as_slice();
    let payload_index = loop {
        let item = Item::first(remaining).unwrap().unwrap();
        if let Some(frame) = item.frame().unwrap()
            && purrdf_lex::cbor::head::with_encoded_head(
                purrdf_lex::cbor::head::UNSIGNED,
                FrameType::Suppress as u64,
                |encoding| encoding == frame.field(FrameField::FrameType),
            )
        {
            break frame.field(FrameField::Payload).as_ptr_range().end.addr()
                - input.as_ptr().addr()
                - 1;
        }
        remaining = &remaining[item.bytes().len()..];
    };
    input[payload_index] ^= 1;
    let file = second(read(&input, ReadCapacity::default()).unwrap());
    assert!(file.frame_wire.iter().any(|frame| {
        frame.frame_type == Some(FrameType::Suppress as u64)
            && frame.payload == PayloadOutcome::Damaged
    }));
    assert!(container_findings(&file).contains(&(0, Check::SuppressFrame, Some(1))));
}

#[test]
fn container_content_checks_require_a_declared_profile_and_a_file_fold() {
    let passed = second(read(vector!("pass-blank-graph"), ReadCapacity::default()).unwrap());
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_rdf(&passed.rdf).unwrap();
    let generic = writer.into_inner();
    let file = second(read(&generic, ReadCapacity::default()).unwrap());
    assert_eq!(container_findings(&file), []);

    let mut limits = ReadLimits::default();
    limits.second_generation.items = 1;
    let file = second(read_with_limits(vector!("current-undefined-duplicate"), limits).unwrap());
    assert!(file.item_refusal.is_some());
    assert_eq!(container_findings(&file), []);
}
