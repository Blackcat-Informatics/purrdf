// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Native Bundle traversal over unchanged profile fixtures.

use purrdf_gts::v2::{
    BundleCheck, BundleWriteProblem, CompactionOutcome, FileFinding, Profile, ReadCapacity,
    ReadFailure, ReadGraph, ReadLimits, SegmentWriteError, SignatureInputs, WholeFileRead, compact,
    compact_segment, read, read_second_only_with_file_outcome,
};
use purrdf_lex::cbor::{Limits, Value, decode_deterministic};

#[test]
fn whole_item_refusal_precedes_opener_body_depth_check() {
    let input = include_bytes!("fixtures/v2/PF-bundle/bundle-read-order.bin");
    let keys = SignatureInputs::default();
    let mut limits = ReadLimits::default();
    limits.second_generation.items = 0;
    limits.second_generation_nesting_depth = 0;
    let WholeFileRead::Unopened(file) =
        read_second_only_with_file_outcome(input, limits, &keys, None).unwrap()
    else {
        panic!("a read with no items cannot open a segment");
    };
    assert!(matches!(file.finding(), FileFinding::ItemCount(_)));

    limits.second_generation.items = 1;
    let error = read_second_only_with_file_outcome(input, limits, &keys, None).unwrap_err();
    assert!(matches!(error.failure, ReadFailure::ItemDepth { .. }));
}

#[test]
fn segment_authoring_uses_source_read_limits_for_nested_bytes() {
    use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};

    let input = include_bytes!("fixtures/v2/PF-bundle/bundle-shared-formed.bin");
    let keys = SignatureInputs::default();
    for formed_budget in [35, 36] {
        let mut limits = ReadLimits::default();
        limits.second_generation.formed_bytes = formed_budget;
        let WholeFileRead::Opened(file) =
            read_second_only_with_file_outcome(input, limits, &keys, None).unwrap()
        else {
            panic!("fixture did not open");
        };
        let ReadGraph::Second(graph) = file.graph else {
            panic!("fixture did not dispatch to generation 2");
        };
        let mut bytes = Vec::new();
        let result = compact_segment(
            &graph,
            0,
            Some(Profile::Bundle),
            Limit::new(u64::MAX),
            &mut LabellingCapacity::new(u64::MAX, u64::MAX),
            &mut bytes,
        );
        if formed_budget == 35 {
            assert!(matches!(
                result,
                Err(SegmentWriteError::Bundle(BundleWriteProblem::Capacity(_)))
            ));
            assert_eq!(bytes.as_slice(), &[] as &[u8]);
        } else {
            assert!(matches!(
                result.unwrap().unwrap().outcome,
                CompactionOutcome::Written(_)
            ));
            assert_ne!(bytes.as_slice(), &[] as &[u8]);
        }
    }
}

#[test]
fn bundle_labelling_refusal_stays_in_nested_result_without_preventing_authoring() {
    use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};
    use purrdf_gts::v2::ReadLabellingLimits;

    let input = include_bytes!("fixtures/v2/PF-bundle/bundle-shared-labelled.bin");
    let keys = SignatureInputs::default();
    // Each nested file's own fold and file fold weigh 86 bytes apiece.
    for bytes_per_read in [171, 172] {
        let mut limits = ReadLimits::default();
        limits.labelling = Some(ReadLabellingLimits {
            bytes_per_read,
            ..ReadLabellingLimits::default()
        });
        let read = read_second_only_with_file_outcome(input, limits, &keys, None).unwrap();
        let mut sidecar = Vec::new();
        read.write_nested_results(&mut sidecar, |_| panic!("expected generation 2"))
            .unwrap();
        let results = decode_deterministic(&sidecar, Limits::DEFAULT).unwrap();
        let record = results.as_array().unwrap()[0].as_array().unwrap();
        let file_result = record[2].as_array().unwrap()[6].as_array().unwrap();
        let refused_weight = file_result[2].as_array().unwrap().iter().any(|entry| {
            let fields = entry.as_array().unwrap();
            fields[0] == Value::from(26_u64)
                && fields[1] == Value::Array(vec![Value::from(2_u64), Value::from(91_u64)])
        });
        assert_eq!(refused_weight, bytes_per_read == 171);
        let WholeFileRead::Opened(file) = read else {
            panic!("fixture did not open");
        };
        let ReadGraph::Second(graph) = file.graph else {
            panic!("fixture did not dispatch to generation 2");
        };
        let mut bytes = Vec::new();
        let result = compact(
            &graph,
            Some(Profile::Bundle),
            Limit::new(u64::MAX),
            &mut LabellingCapacity::new(u64::MAX, u64::MAX),
            &mut bytes,
        );
        assert!(matches!(
            result.unwrap().outcome,
            CompactionOutcome::Written(_)
        ));
        assert_ne!(bytes.as_slice(), &[] as &[u8]);
    }
}

#[test]
fn nested_names_are_ordered_and_shared_names_read_once() {
    let input = include_bytes!("fixtures/v2/PF-bundle/bundle-read-order.bin");
    let keys = SignatureInputs::default();
    let result =
        read_second_only_with_file_outcome(input, ReadLimits::default(), &keys, None).unwrap();
    let WholeFileRead::Opened(file) = result else {
        panic!("Bundle did not open");
    };
    let ReadGraph::Second(graph) = file.graph else {
        panic!("Bundle did not dispatch to generation 2");
    };
    let nested = graph.nested_bundle_reads();
    assert_eq!(nested.len(), 3);
    assert!(nested.iter().all(|result| result.depth == 1));
    assert!(
        nested
            .windows(2)
            .all(|pair| pair[0].digest < pair[1].digest)
    );
    assert_eq!(graph.profile_violations, []);

    let ReadGraph::Second(graph_only) = read(input, ReadCapacity::default()).unwrap() else {
        panic!("graph-only reader did not dispatch to generation 2");
    };
    assert_eq!(graph_only.profile_violations, []);
    assert_eq!(
        graph_only
            .nested_bundle_reads()
            .iter()
            .map(|item| (item.digest, item.depth))
            .collect::<Vec<_>>(),
        nested
            .iter()
            .map(|item| (item.digest, item.depth))
            .collect::<Vec<_>>(),
    );
}

#[test]
fn nested_item_refusal_uses_only_the_remaining_allowance() {
    for remaining in [0, 1] {
        assert_nested_item_refusal(remaining);
    }
}

fn assert_nested_item_refusal(remaining: u64) {
    let input = include_bytes!("fixtures/v2/PF-bundle/bundle-shared-items.bin");
    let keys = SignatureInputs::default();
    let mut limits = ReadLimits::default();
    limits.second_generation.items = 6 + remaining;
    let read = read_second_only_with_file_outcome(input, limits, &keys, None).unwrap();
    let mut encoded = Vec::new();
    read.write_nested_results(&mut encoded, |_| panic!("expected generation 2"))
        .unwrap();
    let value = decode_deterministic(&encoded, Limits::DEFAULT).unwrap();
    let nested = value.as_array().unwrap();
    assert_eq!(nested.len(), 1);
    let record = nested[0].as_array().unwrap();
    let result = record[2].as_array().unwrap();
    let capacity = result[3].as_array().unwrap();
    assert_eq!(capacity[5], Value::from(remaining));
    let file_result = result[6].as_array().unwrap();
    let (offset, length) = if remaining == 0 { (0, 345) } else { (11, 334) };
    let present = |value: u64| Value::Array(vec![Value::from(2_u64), Value::from(value)]);
    assert!(file_result[2].as_array().unwrap().iter().any(|entry| {
        let fields = entry.as_array().unwrap();
        fields[0] == Value::from(20_u64)
            && fields[1] == present(87)
            && fields[4] == present(offset)
            && fields[5] == present(length)
            && fields[6] == present(remaining + 1)
    }));
    if remaining == 0 {
        assert_eq!(file_result[1].as_array().unwrap(), &[] as &[Value]);
    }
    let WholeFileRead::Opened(file) = read else {
        panic!("outer Bundle did not open");
    };
    let ReadGraph::Second(graph) = file.graph else {
        panic!("outer Bundle did not dispatch to generation 2");
    };
    assert_eq!(graph.profile_violations, []);
}

#[test]
fn bundle_authoring_refuses_unbound_and_nonfile_terms_without_writing() {
    use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};

    let keys = SignatureInputs::default();
    let unbound = include_bytes!("fixtures/v2/PF-bundle/bundle-binding-none.bin");
    let not_a_file = include_bytes!("fixtures/v2/PF-bundle/bundle-not-a-file.bin");
    let bound = include_bytes!("fixtures/v2/PF-bundle/bundle-read-order.bin");
    for (input, valid) in [
        (unbound.as_slice(), false),
        (not_a_file.as_slice(), false),
        (bound.as_slice(), true),
    ] {
        let read =
            read_second_only_with_file_outcome(input, ReadLimits::default(), &keys, None).unwrap();
        let WholeFileRead::Opened(file) = read else {
            panic!("fixture did not open");
        };
        let ReadGraph::Second(graph) = file.graph else {
            panic!("fixture did not dispatch to generation 2");
        };
        let mut bytes = Vec::new();
        let result = compact(
            &graph,
            Some(Profile::Bundle),
            Limit::new(u64::MAX),
            &mut LabellingCapacity::new(u64::MAX, u64::MAX),
            &mut bytes,
        );
        if valid {
            assert!(matches!(
                result.unwrap().outcome,
                CompactionOutcome::Written(_)
            ));
            let read =
                read_second_only_with_file_outcome(&bytes, ReadLimits::default(), &keys, None)
                    .unwrap();
            let WholeFileRead::Opened(file) = read else {
                panic!("compacted Bundle did not open");
            };
            let ReadGraph::Second(graph) = file.graph else {
                panic!("compacted Bundle did not dispatch to generation 2");
            };
            assert_eq!(graph.nested_bundle_reads().len(), 3);
        } else {
            let problem = result.unwrap_err();
            if input == unbound {
                assert!(matches!(
                    problem,
                    SegmentWriteError::Bundle(BundleWriteProblem::Check {
                        check: BundleCheck::Binding,
                        count: 1,
                    })
                ));
            } else {
                assert!(matches!(
                    problem,
                    SegmentWriteError::Bundle(BundleWriteProblem::NestedFile(_))
                ));
            }
            assert_eq!(bytes.as_slice(), &[] as &[u8]);
        }
    }
}
