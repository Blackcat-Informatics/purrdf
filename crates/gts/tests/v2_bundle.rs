// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Native Bundle traversal and registry 3 authoring.

use purrdf_gts::v2 as fixture_v2;
#[path = "support/registry.rs"]
mod registry;

use purrdf_gts::v2::{
    BundleCheck, BundleWriteProblem, CompactionOutcome, FileFinding, Profile, ReadCapacity,
    ReadFailure, ReadGraph, ReadLimits, SegmentWriteError, SignatureInputs, WholeFileRead, compact,
    compact_segment, read, read_second_only_with_file_outcome,
};
use purrdf_lex::cbor::{Limits, Value, decode_deterministic};

fn source(member: Option<&[u8]>) -> Vec<u8> {
    source_with(|writer| member.map(|bytes| writer.add_blob(bytes, None).unwrap()))
}

fn source_with(
    bind: impl FnOnce(&mut fixture_v2::SegmentWriter<Vec<u8>>) -> Option<[u8; 32]>,
) -> Vec<u8> {
    use fixture_v2::{
        Binding, Line, RdfFold, ReferenceFold, Referent, ResolvedLeaf, SegmentWriter, Term,
    };
    use std::borrow::Cow;

    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    let mut fold = RdfFold::default();
    let terms = [
        "urn:m",
        purrdf_iri::vocab::rdf::TYPE,
        "https://w3id.org/gts/pf/bundle#NestedFile",
    ]
    .map(|iri| fold.intern_term(Term::Iri(Cow::Borrowed(iri))).unwrap());
    fold.add_line(Line::Quad(terms, None)).unwrap();
    let mut references = ReferenceFold::default();
    if let Some(digest) = bind(&mut writer) {
        references.bindings.push(Binding {
            term: ResolvedLeaf::Named(terms[0]),
            referent: Referent::Blob(digest),
        });
    }
    writer.add_rdf_with_references(&fold, &references).unwrap();
    writer.add_commit().unwrap();
    writer.into_inner()
}

fn sample_member(sample: &[u8]) -> Vec<u8> {
    let ReadGraph::Second(graph) = read(sample, ReadCapacity::default()).unwrap() else {
        panic!("expected a generation 2 sample");
    };
    registry::linked_segment(&graph.blobs[0].bytes, 3)
}

// Declare the Bundle on the wire so a foreign descendant can exercise
// the reader without passing through the checked authoring path.
fn declared(member: &[u8]) -> Vec<u8> {
    let mut bytes = source(Some(member));
    fixture_v2::write_header(&mut bytes, Some(Profile::Bundle), None, None).unwrap();
    bytes
}

#[test]
fn nested_registry_checks_leave_bundle_framing_independent() {
    use fixture_v2::{
        CoSignError, CompositeSigning, OrphanClose, SegmentWriter, ValueName,
        append_cosigned_commit_with_mode, close_orphan,
    };
    use purrdf_gts::cose::{SigningKeyRef, composite};

    let signer = composite::SigningKey::from_bytes(&[17; 64]).unwrap();
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_commit().unwrap();
    let member = writer.into_inner();
    let future = registry::future_segment(&member);
    for suffix in [&member, &future] {
        let grandchild = [member.as_slice(), suffix].concat();
        let mut input = declared(&declared(&grandchild));
        input.extend_from_slice(&member);
        let signatures = SignatureInputs::default();
        let WholeFileRead::Opened(core) =
            fixture_v2::read_core_with_dispatch(&input, ReadLimits::default(), &signatures, None)
                .unwrap()
        else {
            panic!("expected an opened file");
        };
        let ReadGraph::Second(core) = core.graph else {
            panic!("expected a generation 2 Bundle");
        };
        let error = core.into_complete_rdf().unwrap_err();
        assert!(matches!(error.failure, ReadFailure::UncheckedBundle));
        let ReadGraph::Second(graph) = read(&input, ReadCapacity::default()).unwrap() else {
            panic!("expected a generation 2 source");
        };
        assert_eq!(graph.nested_bundle_reads().len(), 2);
        assert_eq!(graph.profile_violations, []);
        let mut closed = input.clone();
        let closure = close_orphan(
            &mut closed,
            &input,
            ReadLimits::default(),
            &signatures,
            None,
            |bytes, offset, suffix| {
                assert_eq!(offset, bytes.len() as u64);
                bytes.extend_from_slice(suffix);
                Ok(true)
            },
        )
        .unwrap();
        let mut candidate = input.clone();
        let signed = append_cosigned_commit_with_mode(
            &mut candidate,
            &[SigningKeyRef::Composite(&signer)],
            CompositeSigning::Deterministic,
        );
        if suffix == &member {
            graph.into_complete_rdf().unwrap();
            signed.unwrap();
            assert!(candidate.len() > input.len());
            assert_eq!(closure, OrphanClose::Closed);
            assert!(closed.len() > input.len());
        } else {
            assert_eq!(closure, OrphanClose::NotEligible);
            assert_eq!(closed, input);
            assert!(matches!(
                signed,
                Err(CoSignError::Write(SegmentWriteError::SourceRead(error)))
                    if matches!(error.failure, ReadFailure::NestedRegistry { version: Some(4), .. })
            ));
            assert_eq!(candidate, input);
            let error = graph.into_complete_rdf().unwrap_err();
            assert_eq!(error.offset, member.len());
            assert!(
                matches!(error.failure, ReadFailure::NestedRegistry { digest, version: Some(4) }
                if digest == ValueName::of(&grandchild).digest)
            );
        }
    }
}

#[test]
fn an_external_binding_cannot_establish_the_member_registry() {
    let leaf = fixture_v2::SegmentWriter::new(Vec::new())
        .unwrap()
        .into_inner();
    let name = fixture_v2::ValueName::of(&leaf);
    let mut missing = source_with(|writer| {
        writer.add_external_blob(name, None).unwrap();
        Some(name.digest)
    });
    fixture_v2::write_header(&mut missing, Some(Profile::Bundle), None, None).unwrap();
    for (available, bytes) in [(true, declared(&leaf)), (false, missing)] {
        for input in [&bytes, &declared(&bytes)] {
            let ReadGraph::Second(graph) = read(input, ReadCapacity::default()).unwrap() else {
                panic!("expected a generation 2 Bundle");
            };
            if available {
                graph.require_current_registry().unwrap();
            } else {
                assert!(matches!(
                    graph.require_current_registry().unwrap_err().failure,
                    ReadFailure::UncheckedBundle
                ));
            }
        }
    }
}

#[test]
fn authoring_counts_depth_and_shares_the_budget_across_descendants() {
    use fixture_v2::{Item, SegmentWriter, ValueName};
    use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};

    let author = |child: &[u8], items| {
        let input = source(Some(child));
        let capacity = ReadCapacity {
            items,
            ..ReadCapacity::default()
        };
        let ReadGraph::Second(graph) = read(&input, capacity).unwrap() else {
            panic!("expected a generation 2 source");
        };
        let mut sink = Vec::new();
        let result = compact(
            &graph,
            Some(Profile::Bundle),
            Limit::new(u64::MAX),
            &mut LabellingCapacity::new(u64::MAX, u64::MAX),
            &mut sink,
        );
        match result {
            Ok(report) => {
                assert!(matches!(report.outcome, CompactionOutcome::Written(_)));
                assert_ne!(sink, [] as [u8; 0]);
                Ok(())
            }
            Err(error) => {
                assert_eq!(sink, [] as [u8; 0]);
                Err(error)
            }
        }
    };
    let leaf = SegmentWriter::new(Vec::new()).unwrap().into_inner();
    let child = declared(&leaf);
    let mut rest = child.as_slice();
    let mut count = 0;
    while let Some(item) = Item::first(rest).unwrap() {
        count += 1;
        rest = &rest[item.bytes().len()..];
    }
    for items in [count, count + 1] {
        let capacity = ReadCapacity {
            items,
            ..ReadCapacity::default()
        };
        let ReadGraph::Second(graph) = read(&child, capacity).unwrap() else {
            panic!("expected the declared Bundle");
        };
        if items == count {
            assert!(
                matches!(graph.require_current_registry().unwrap_err().failure,
                ReadFailure::NestedCapacity(digest) if digest == ValueName::of(&leaf).digest)
            );
        } else {
            graph.require_current_registry().unwrap();
        }
    }
    assert!(matches!(author(&child, count),
        Err(SegmentWriteError::Bundle(BundleWriteProblem::Capacity(digest)))
        if digest == ValueName::of(&leaf).digest));
    author(&child, count + 1).unwrap();
    let fourth = declared(&declared(&child));
    author(&fourth, u64::MAX).unwrap();
    assert!(matches!(
        author(&declared(&fourth), u64::MAX),
        Err(SegmentWriteError::Bundle(BundleWriteProblem::Check {
            check: BundleCheck::Depth,
            count: 1,
        }))
    ));
}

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

    let member = sample_member(include_bytes!(
        "fixtures/v2/PF-bundle/bundle-shared-formed.bin"
    ));
    let input = source(Some(&member));
    let keys = SignatureInputs::default();
    for formed_budget in [35, 36] {
        let mut limits = ReadLimits::default();
        limits.second_generation.formed_bytes = formed_budget;
        let WholeFileRead::Opened(file) =
            read_second_only_with_file_outcome(&input, limits, &keys, None).unwrap()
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

    let member = sample_member(include_bytes!(
        "fixtures/v2/PF-bundle/bundle-shared-labelled.bin"
    ));
    let unprofiled = source(Some(&member));
    let ReadGraph::Second(graph) = read(&unprofiled, ReadCapacity::default()).unwrap() else {
        panic!("expected a generation 2 source");
    };
    let CompactionOutcome::Written(input) = compact(
        &graph,
        Some(Profile::Bundle),
        Limit::new(u64::MAX),
        &mut LabellingCapacity::new(u64::MAX, u64::MAX),
        Vec::new(),
    )
    .unwrap()
    .outcome
    else {
        panic!("expected a complete Bundle");
    };
    let keys = SignatureInputs::default();
    // Each nested file's own fold and file fold weigh 86 bytes apiece.
    for bytes_per_read in [171, 172] {
        let mut limits = ReadLimits::default();
        limits.labelling = Some(ReadLabellingLimits {
            bytes_per_read,
            ..ReadLabellingLimits::default()
        });
        let read = read_second_only_with_file_outcome(&input, limits, &keys, None).unwrap();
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
fn bundle_authoring_requires_bound_current_files_before_writing() {
    use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};

    let keys = SignatureInputs::default();
    let mut writer = fixture_v2::SegmentWriter::new(Vec::new()).unwrap();
    writer.add_commit().unwrap();
    let member = writer.into_inner();
    let foreign = [member.clone(), registry::future_segment(&member)].concat();
    let mut unreadable = Vec::new();
    fixture_v2::write_header(&mut unreadable, Some(Profile::Bundle), None, None).unwrap();
    unreadable[7] = 0; // The optional profile must carry a positive code.
    let current = [member.as_slice(), member.as_slice()].concat();
    for child in [
        None,
        Some(b"not a file".as_slice()),
        Some(foreign.as_slice()),
        Some(unreadable.as_slice()),
        Some(current.as_slice()),
    ] {
        let input = source(child);
        let read =
            read_second_only_with_file_outcome(&input, ReadLimits::default(), &keys, None).unwrap();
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
        if child == Some(current.as_slice()) {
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
            assert_eq!(graph.nested_bundle_reads().len(), 1);
            graph.require_current_registry().unwrap();
        } else {
            let problem = result.unwrap_err();
            if child.is_none() {
                assert!(matches!(
                    problem,
                    SegmentWriteError::Bundle(BundleWriteProblem::Check {
                        check: BundleCheck::Binding,
                        count: 1,
                    })
                ));
            } else if child == Some(unreadable.as_slice()) {
                let outer = declared(&unreadable);
                let ReadGraph::Second(nested) =
                    fixture_v2::read(&outer, ReadCapacity::default()).unwrap()
                else {
                    panic!("expected a generation 2 Bundle");
                };
                let rejected = nested.require_current_registry().unwrap_err();
                let ReadFailure::NestedWire { digest, cause } = rejected.failure else {
                    panic!("expected a member wire violation");
                };
                assert_eq!(digest, fixture_v2::ValueName::of(&unreadable).digest);
                assert_eq!(rejected.offset, 0);
                assert_eq!(cause.reason, fixture_v2::MalformedReason::UnregisteredValue);
                assert_eq!(cause.offset, 7);
                assert!(
                    matches!(problem, SegmentWriteError::Bundle(BundleWriteProblem::Read { cause: error, .. })
                    if error.offset == rejected.offset && matches!(error.failure, ReadFailure::Wire(wire)
                        if wire == cause))
                );
            } else if child == Some(foreign.as_slice()) {
                assert!(
                    matches!(problem, SegmentWriteError::Bundle(BundleWriteProblem::Read { cause, .. })
                    if cause.offset == member.len() && matches!(cause.failure, ReadFailure::Registry(4)))
                );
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
