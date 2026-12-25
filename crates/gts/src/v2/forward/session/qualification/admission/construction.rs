// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P1 and P7 construction recipes and P12 publication operations.

use super::Json;
use crate::v2::{
    AppendOutcome, Audience, CheckedAppend, CompositeSigning, FrameType, MalformedReason,
    ParityFindingKind, PayloadBudget, RdfGraph, ReadFailure, ReadGraph, ReadLimits,
    RecipientWriter, ResyncScan, SegmentWriter, SignatureInputs, ValueName, append_checked,
    read_with_inputs, sealing, snapshot,
};
use crate::{cose::SigningKeyRef, fixture::fixed_composite_key};
use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};
use purrdf_hash::hex::encode;
use std::{
    io::{self, Write},
    num::NonZeroUsize,
};

type Fields = Vec<(&'static str, Json)>;

fn append(dst: &mut Vec<u8>, part: &[u8]) -> io::Result<u64> {
    dst.write_all(part)?;
    Ok(dst.len() as u64)
}

fn whole<'a>(bytes: &'a [u8], keys: Option<&'a sealing::SealingInputs>) -> RdfGraph<'a> {
    let ReadGraph::Second(graph) = read_with_inputs(
        bytes,
        ReadLimits::default(),
        &SignatureInputs::default(),
        keys,
    )
    .unwrap() else {
        panic!("expected generation 2")
    };
    graph.require_current_registry().unwrap();
    assert_eq!(graph.invalid_commits, []);
    assert!(graph.framing_tail.is_none());
    graph
}

pub(super) fn dispatch(bytes: &[u8]) -> Fields {
    assert!(!bytes.starts_with(&[0x87, 1, 2]));
    let structural = AppendOutcome::inspect(bytes, false).unwrap();
    let mut calls = 0;
    let observed = append_checked(
        bytes.to_vec(),
        bytes.to_vec(),
        None,
        ReadLimits::default(),
        &SignatureInputs::default(),
        None,
        NonZeroUsize::MIN,
        |dst, part| {
            calls += 1;
            append(dst, part)
        },
    )
    .unwrap();
    let (code, label) = match observed {
        CheckedAppend::Opened {
            outcome: outcome @ AppendOutcome::Appended,
            mut writer,
        } => {
            assert_eq!(bytes, []);
            assert_eq!(calls, 1);
            writer.add_commit().unwrap();
            whole(&writer.into_inner(), None);
            (outcome as u64, "appended")
        }
        CheckedAppend::Refused {
            outcome: outcome @ AppendOutcome::RefusedGeneration,
            sink,
        } => {
            assert_eq!(sink, bytes);
            assert_eq!(calls, 0);
            (outcome as u64, "refused_generation")
        }
        other => panic!("unexpected append {other:?}"),
    };
    assert_eq!(code, structural as u64);
    vec![(
        "append_outcome",
        Json::object([("code", Json::from(code)), ("outcome", Json::from(label))]),
    )]
}

pub(super) fn marker(input: &[u8]) -> Fields {
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_commit().unwrap();
    let bytes = writer.into_inner();
    let n = bytes.len();
    let mut writer =
        SegmentWriter::append_resync(bytes, n as u64, NonZeroUsize::MIN, append).unwrap();
    writer.add_commit().unwrap();
    let image = writer.into_inner();
    whole(&image, None);
    let pattern = &image[n..n + 20];
    assert_eq!(pattern, input);
    for k in 1..pattern.len() {
        assert_ne!(pattern[..k], pattern[pattern.len() - k..]);
    }
    let output = purrdf_hash::blake3::derive_key("gts2 header", &[0x81, 5]);
    assert_eq!(output[..16], pattern[4..]);
    vec![(
        "result",
        Json::object([
            ("output", Json::from(encode(&output))),
            ("marker", Json::from(encode(&pattern[4..]))),
            ("pattern", Json::from(encode(pattern))),
        ]),
    )]
}

fn sealed_blob(input: &[u8]) -> (Vec<u8>, sealing::SealingInputs) {
    use sealing::{SealingInputs, SegmentInput, SegmentKey};
    let k = purrdf_hash::blake3::derive_key("test member", input);
    let key = SegmentKey::from_bytes(k);
    let id = [9; 32];
    let mut writer = RecipientWriter::new(Vec::new()).unwrap();
    writer
        .add_audience(Audience {
            id,
            key: &key,
            recipients: &[],
            context: b"member evidence",
        })
        .unwrap();
    let mut nonce = 0;
    writer
        .add_private_blob(&id, input, || {
            nonce += 1;
            Ok(nonce)
        })
        .unwrap();
    writer
        .add_signed_commit_with_mode(&[], CompositeSigning::Deterministic)
        .unwrap();
    let bytes = writer.into_inner();
    let keys = SealingInputs::new(&[SegmentInput { id, key: &k }], &[]).unwrap();
    (bytes, keys)
}

pub(super) fn sealed() -> Fields {
    let member = ValueName::of(b"row");
    let (bytes, keys) = sealed_blob(b"row");
    let [opaque, opened] = [None, Some(&keys)].map(|granted| {
        let graph = whole(&bytes, granted);
        assert_eq!(
            graph.blobs.iter().any(|blob| blob.name == member),
            granted.is_some()
        );
        assert!(graph.index_checks.is_empty() && graph.sealed_member_findings.is_empty());
        Json::array(graph.frame_failures.iter().filter_map(|failure| {
            let ReadFailure::Wire(error) = failure.failure else {
                return None;
            };
            (error.reason == MalformedReason::ForbiddenCombination)
                .then_some(Json::from(failure.offset as u64))
        }))
    });
    assert_eq!(opaque, opened);
    vec![("p8_28_findings", opened)]
}

pub(super) fn publication(frozen: &super::super::Frozen, case: &Json) -> Json {
    use super::text;
    use crate::v2::{Visibility, state};
    let examples = frozen.description("P12/executables.json");
    let releases = ["wasm", "lua"].map(|name| {
        let example = super::super::array(&examples["cases"])
            .iter()
            .find(|row| text(&row["label"]) == name)
            .unwrap();
        let bytes = frozen.bytes(&format!("P12/{}", text(&example["input_file"])));
        (example, bytes)
    });
    if text(&case["label"]) != "private-release" {
        return state::observe_publication(case, &releases);
    }
    // P12 section 7 allows exactly one P8 wrapping level. Check that
    // unsealing restores the original release, then withhold the key.
    let calls = state::guest::ENTRY_CALLS.get();
    let mut disclosures = 0;
    for (record, release) in &releases {
        let (bytes, keys) = sealed_blob(release);
        let opened = whole(&bytes, Some(&keys));
        let member = opened
            .blobs
            .iter()
            .find(|blob| blob.name == ValueName::of(release))
            .unwrap();
        assert!(member.bytes.as_ref() == release.as_slice());
        let inner = whole(&member.bytes, None);
        let count = inner
            .frame_wire
            .iter()
            .filter(|frame| frame.frame_type == Some(FrameType::Executable as u64))
            .count();
        assert_eq!(count, 1, "{}", text(&record["label"]));
        let denied = whole(&bytes, None);
        assert!(
            matches!(denied.visibility,Visibility::Incomplete{unopened_sealed,..} if unopened_sealed > 0)
        );
        assert!(denied.blobs.iter().all(|blob| blob.name != member.name));
        disclosures += denied
            .frame_wire
            .iter()
            .filter(|frame| frame.frame_type == Some(FrameType::Executable as u64))
            .count();
    }
    Json::object([
        ("visibility", Json::from("opaque")),
        ("descriptor_disclosures", Json::from(disclosures)),
        (
            "guest_calls",
            Json::from(state::guest::ENTRY_CALLS.get() - calls),
        ),
    ])
}

pub(super) fn parity() -> Fields {
    let mut writer = SegmentWriter::new_structural_indexed_live(Vec::new()).unwrap();
    writer.add_commit().unwrap();
    writer
        .close_indexed(
            Limit::new(0),
            &mut LabellingCapacity::new(u64::MAX, u64::MAX),
        )
        .unwrap();
    let bytes = writer.into_inner();
    let g = whole(&bytes, None);
    assert_eq!(g.index_checks.len(), 1);
    assert_eq!(g.profile_violations, []);
    assert!(
        g.frame_wire.iter().map(|frame| frame.frame_type).eq([
            FrameType::Commit,
            FrameType::StructuralIndex,
            FrameType::Parity
        ]
        .map(|kind| Some(kind as u64)))
    );
    let covered = !g
        .parity_findings
        .iter()
        .any(|f| matches!(f.kind, ParityFindingKind::UnprotectedTail(_)));
    assert_eq!(g.parity_findings, []);
    vec![("final_span_covered", Json::Bool(covered))]
}

// P8 7.2 step 8 starts with authenticated plaintext. The storage tag
// must fail before the budget debit or any attempt to obtain the body.
pub(super) fn forbidden_storage(case: &Json) -> Fields {
    use super::{text, uint};
    use crate::v2::forward::{FrameFindings, FrameFold, OpaqueReason, PayloadVerdict};
    use crate::v2::{REGISTRY_VERSION, payload};
    let registry = uint(&case["header_registry_version"]);
    assert_eq!(registry, REGISTRY_VERSION);
    assert_eq!(uint(&case["reader_registry_version"]), registry);
    let registry = std::num::NonZeroU64::new(registry).unwrap();
    let kind = u8::try_from(uint(&case["inner_type"])).unwrap();
    assert_eq!(kind, sealing::InnerKind::Snapshot as u8);
    assert_eq!(super::super::array(&case["inner_content"]), &[] as &[Json]);
    let pair = &[0x82, 1, 0x40];
    let plain = |storage: &[u8]| sealing::plain(kind, &[0x80], pair, storage);
    let mut budget = PayloadBudget::new(ReadLimits::default().second_generation.payload);
    let control = plain(&[0x81, 1]);
    let opened = sealing::OpenedInner::decode(&control, registry, &mut budget, |_| {}).unwrap();
    assert_eq!(opened.payload.as_ref(), pair);
    assert_eq!(budget.charged(), pair.len() as u64);

    let (storage, field, counter) = match text(&case["label"]) {
        "snapshot-compressed" => {
            let [tag, codec] = super::super::array(&case["inner_storage"]) else {
                panic!("compressed storage")
            };
            assert_eq!((uint(tag), uint(codec)), (2, 1));
            (
                plain(&[0x82, 2, 1]),
                "decompressions",
                &payload::DECOMPRESSIONS,
            )
        }
        "sealed-reference" => {
            assert_eq!(uint(&case["inner_storage_tag"]), 3);
            (
                plain(&[0x82, 3, 0]),
                "reference_lookups",
                &payload::REFERENCE_LOOKUPS,
            )
        }
        _ => unreachable!(),
    };
    let before = counter.get();
    let failure = sealing::OpenedInner::decode(&storage, registry, &mut budget, |_| {
        panic!("refused before resolution")
    })
    .unwrap_err();
    let work = counter.get() - before;
    assert_eq!(budget.charged(), pair.len() as u64);
    let mut findings = FrameFindings::default();
    let mut verdict = PayloadVerdict::Verified;
    let fold = crate::v2::forward::sealing::refusal(failure, &mut findings, &mut verdict).unwrap();
    let cause = findings.wire.unwrap();
    assert_eq!(cause.reason, MalformedReason::ForbiddenCombination);
    assert_eq!(fold, FrameFold::Opaque(OpaqueReason::Malformed));
    assert_eq!(verdict, PayloadVerdict::Verified);
    vec![
        ("reason", Json::from("forbidden_combination")),
        ("finding", Json::from("malformed_value")),
        ("opaque_reason", Json::from("malformed")),
        (field, Json::from(work)),
    ]
}

// P1 section 2.1a. Every dedicated producer supplies its own complete
// segment. The checked append must preserve it, even after a known head.
pub(super) fn fresh_run(frozen: &super::super::Frozen, case: &Json) -> Fields {
    use crate::v2::{DedicatedAppend, Item, LineageFinding, append_dedicated_checked};
    let (archive, _) = snapshot::SnapshotWriter::new(Vec::new(), 0, 65_536)
        .unwrap()
        .publish(&[])
        .unwrap();
    let boundary = whole(&archive, None)
        .segment_extents()
        .last()
        .unwrap()
        .1
        .start;
    assert!(boundary > 0);
    let (prefix, closing) = archive.split_at(boundary);
    let materials = frozen.description("P10/snapshot-authority/materials.json");
    let signed = snapshot::authority_tests::envelope(&materials, "base");
    let (release, working) = crate::v2::state::working_pair();
    let (certified, carrier) = crate::v2::certification::certification_pair();
    let pairs = [
        ("P10 QD-3", prefix, closing),
        ("P10 QSA-1 complete segment", prefix, signed.as_slice()),
        ("P11 carrier", certified.as_slice(), carrier.as_slice()),
        ("P12 working", release.as_slice(), working.as_slice()),
    ];
    assert_eq!(super::text(&case["predecessor"]), "readable");
    assert!(
        super::super::array(&case["dedicated"])
            .iter()
            .map(super::text)
            .eq(pairs.map(|p| p.0))
    );
    let mut common = None;
    for (name, source, segment) in pairs {
        let DedicatedAppend::Appended { sink, end, outcome } = append_dedicated_checked(
            source.to_vec(),
            source.to_vec(),
            None,
            ReadLimits::default(),
            &SignatureInputs::default(),
            None,
            segment,
            append,
        )
        .unwrap() else {
            panic!("dedicated append refused for {name}")
        };
        assert_eq!(outcome, AppendOutcome::Appended);
        assert_eq!(end, sink.len() as u64);
        assert_eq!(&sink[source.len()..], segment);
        let graph = whole(&sink, None);
        let offset = source.len();
        assert_eq!(
            graph.lineage_findings,
            [(offset, LineageFinding::Begins)],
            "{name}"
        );
        let mut run = graph
            .segment_extents()
            .filter(|(_, extent)| extent.start >= offset);
        let extent = run.next().unwrap().1;
        assert_eq!(extent, offset..sink.len());
        let count = 1 + run.count();
        let header = Item::first(&sink[extent]).unwrap().unwrap();
        let fields = vec![
            ("header_hex", Json::from(encode(header.bytes()))),
            ("lineage_finding", Json::from("lineage_begins")),
            ("run_segments", Json::from(count)),
        ];
        if let Some(expected) = &common {
            assert_eq!(expected, &fields, "{name}");
        } else {
            common = Some(fields);
        }
    }
    common.unwrap()
}

pub(super) fn lineage(embedded: bool) -> Fields {
    use snapshot::{PublicCheckpoint, SnapshotAssertion};
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_blob(b"initial", None).unwrap();
    let state = writer.add_commit().unwrap();
    let mut file = writer.into_inner();
    let signing = fixed_composite_key(32);
    let limits = ReadLimits::default();
    let keys = SignatureInputs::default();
    let final_step = if embedded { 6u8 } else { 1 };
    let mut ordinal = 0;
    for step in 1..=final_step {
        let start = file.len();
        let CheckedAppend::Opened {
            mut writer,
            outcome,
        } = append_checked(
            file.clone(),
            file,
            None,
            limits,
            &keys,
            None,
            NonZeroUsize::MIN,
            append,
        )
        .unwrap()
        else {
            panic!("valid append refused")
        };
        assert_eq!(outcome, AppendOutcome::Appended);
        writer.add_blob(&[step], None).unwrap();
        if step == 6 {
            writer
                .add_snapshot_assertion(
                    SnapshotAssertion::Checkpoint(PublicCheckpoint {
                        history: [77; 32],
                        release: 6,
                        state,
                    }),
                    SigningKeyRef::Composite(&signing),
                    CompositeSigning::Deterministic,
                )
                .unwrap();
        }
        writer.add_commit().unwrap();
        file = writer.into_inner();
        let mut budget = PayloadBudget::new(limits.second_generation.payload);
        let opener = ResyncScan::new(&file)
            .scan(start..start + 1, &mut budget)
            .unwrap()
            .unwrap()
            .header;
        let lineage = opener.lineage().unwrap();
        ordinal = lineage.ordinal.get();
        assert_eq!(ordinal, u64::from(step));
    }
    let g = whole(&file, None);
    assert_eq!(g.segment_durability.len(), usize::from(final_step) + 1);
    assert_eq!(g.lineage_findings, []);
    vec![
        ("lineage", Json::from("present")),
        ("ordinal", Json::from(ordinal)),
    ]
}
