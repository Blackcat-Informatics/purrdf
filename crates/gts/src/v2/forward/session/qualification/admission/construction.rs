// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P1 and P7 construction recipes. Only the P1 dispatch probes take file bytes.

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

pub(super) fn sealed() -> Fields {
    use sealing::{SealingInputs, SegmentInput, SegmentKey};
    let k = [0x68; 32];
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
    let member = ValueName::of(b"row");
    let mut nonce = 0;
    writer
        .add_private_blob(&id, b"row", || {
            nonce += 1;
            Ok(nonce)
        })
        .unwrap();
    writer
        .add_signed_commit_with_mode(&[], CompositeSigning::Deterministic)
        .unwrap();
    let bytes = writer.into_inner();
    let keys = SealingInputs::new(&[SegmentInput { id, key: &k }], &[]).unwrap();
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
