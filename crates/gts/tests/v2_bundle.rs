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
    assert_eq!(capacity[6], Value::from(remaining));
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

/// The seven bundle cases whose nested results derive from the text, read with
/// their frozen capacity and caller inputs.
const FROZEN: [(&[u8], &str); 7] = [
    (
        include_bytes!("fixtures/v2/PF-bundle/bundle-read-order.bin"),
        include_str!("fixtures/v2/PF-bundle/bundle-read-order.json"),
    ),
    (
        include_bytes!("fixtures/v2/PF-bundle/bundle-shared-allowance.bin"),
        include_str!("fixtures/v2/PF-bundle/bundle-shared-allowance.json"),
    ),
    (
        include_bytes!("fixtures/v2/PF-bundle/bundle-shared-formed.bin"),
        include_str!("fixtures/v2/PF-bundle/bundle-shared-formed.json"),
    ),
    (
        include_bytes!("fixtures/v2/PF-bundle/bundle-shared-items.bin"),
        include_str!("fixtures/v2/PF-bundle/bundle-shared-items.json"),
    ),
    (
        include_bytes!("fixtures/v2/PF-bundle/bundle-shared-labelled.bin"),
        include_str!("fixtures/v2/PF-bundle/bundle-shared-labelled.json"),
    ),
    (
        include_bytes!("fixtures/v2/PF-bundle/bundle-signed-file-whole.bin"),
        include_str!("fixtures/v2/PF-bundle/bundle-signed-file-whole.json"),
    ),
    (
        include_bytes!("fixtures/v2/PF-bundle/bundle-nested-damaged-untrusted-unopened.bin"),
        include_str!("fixtures/v2/PF-bundle/bundle-nested-damaged-untrusted-unopened.json"),
    ),
];

/// The read limits of a frozen `capacity` object.
fn frozen_limits(capacity: &purrdf_lex::json::Value) -> ReadLimits {
    use purrdf_gts::v2::ReadLabellingLimits;

    let field = |name: &str| capacity[name].as_u64().unwrap();
    let mut limits = ReadLimits::default();
    let read = &mut limits.second_generation;
    read.payload.stored_bytes_per_frame = field("stored_bytes_per_frame");
    read.payload.decoded_bytes_per_frame = field("decoded_bytes_per_frame");
    read.payload.decoded_bytes_per_read = field("decoded_bytes_per_read");
    read.items = field("items_per_read");
    read.rebuilt_bytes = field("rebuilt_bytes_per_read");
    read.formed_bytes = field("formed_bytes_per_read");
    limits.work.labelling_units = field("labelling_units");
    limits.work.cryptographic_units = field("cryptographic_units");
    limits.labelling = Some(ReadLabellingLimits {
        lines_per_fold: field("labelled_lines"),
        bytes_per_read: field("labelled_bytes_per_read"),
    });
    limits
}

/// Blank the fields of a `read_result` that describe the reader rather than
/// the read: its registry version and the profiles it implements. The frozen
/// reader implements PF-bundle alone; this reader states its own claim.
fn without_reader_claim(result: &mut Value) {
    let Value::Array(fields) = result else {
        panic!("a read result is an array");
    };
    fields[1] = Value::Null;
    fields[2] = Value::Null;
}

/// Every nested read draws on the seven values the outer read and the nested
/// reads before it left, in breadth-first order of ascending name: the outer
/// result and the nested results, each with its stated capacity, equal the
/// frozen results of the seven corrected bundle cases. A capacity refusal in a
/// nested file stays an ordinary finding of its result.
#[test]
fn nested_results_state_the_remaining_allowances_of_the_frozen_cases() {
    use purrdf_gts::v2::HeldKey;
    use purrdf_gts::v2::sealing::SealingInputs;
    use purrdf_hash::hex;
    use purrdf_lex::json;

    for (bytes, manifest) in FROZEN {
        let manifest = json::read(manifest).unwrap();
        let name = manifest["name"].as_str().unwrap();
        let case = &manifest["cases"][0];
        let read = &case["read"];
        let id = |text: &json::Value| -> [u8; 32] {
            hex::decode(text.as_str().unwrap())
                .unwrap()
                .try_into()
                .unwrap()
        };
        let list = |field: &str| read[field].as_array().cloned().unwrap_or_default();
        let trusted = list("trusted_keys").iter().map(id).collect();
        let held_keys = list("held_keys");
        let public_keys: Vec<Vec<u8>> = held_keys
            .iter()
            .map(|key| hex::decode(key[2].as_str().unwrap()).unwrap())
            .collect();
        let held = held_keys
            .iter()
            .zip(&public_keys)
            .map(|(key, public_key)| HeldKey {
                key_id: id(&key[0]),
                algorithm: key[1].as_u64().unwrap(),
                public_key,
            })
            .collect();
        let keys = SignatureInputs::new(trusted, held);
        let sealing = read["sealing_input"].as_object().map(|input| {
            assert!(
                input
                    .values()
                    .all(|list| list.as_array().unwrap().is_empty())
            );
            SealingInputs::new(&[], &[]).unwrap()
        });
        let outcome = read_second_only_with_file_outcome(
            bytes,
            frozen_limits(&case["capacity"]),
            &keys,
            sealing.as_ref(),
        )
        .unwrap();
        let mut outer = Vec::new();
        outcome
            .write_read_result(&mut outer, |_| panic!("expected generation 2"))
            .unwrap();
        let mut nested = Vec::new();
        outcome
            .write_nested_results(&mut nested, |_| panic!("expected generation 2"))
            .unwrap();
        let decode = |bytes: &[u8]| decode_deterministic(bytes, Limits::DEFAULT).unwrap();
        let frozen = |field: &str| decode(&hex::decode(case[field].as_str().unwrap()).unwrap());
        let (mut outer, mut expected_outer) = (decode(&outer), frozen("read_result"));
        without_reader_claim(&mut outer);
        without_reader_claim(&mut expected_outer);
        assert_eq!(outer, expected_outer, "{name}: outer result");
        let (mut nested, mut expected_nested) = (decode(&nested), frozen("nested_results"));
        for list in [&mut nested, &mut expected_nested] {
            let Value::Array(records) = list else {
                panic!("nested_results is an array");
            };
            for record in records {
                let Value::Array(fields) = record else {
                    panic!("a nested result is an array");
                };
                without_reader_claim(&mut fields[2]);
            }
        }
        assert_eq!(nested, expected_nested, "{name}: nested results");
    }
}
