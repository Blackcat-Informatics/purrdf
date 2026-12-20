// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P8 private pack layout and key use under a registry 3 opener.

use super::{Audience, RecipientWriter, SealedWriteError};
use crate::v2::{
    CompositeSigning, PrivatePack, ReadFailure, ValueName,
    sealing::{InnerFrame, InnerKind, SegmentKey},
};

/// The member index completes the pack run. Invalid layouts consume no key use.
#[test]
fn private_packs_close_the_run_with_a_single_member_index() {
    let key = SegmentKey::from_bytes(std::array::from_fn(|i| i as u8));
    let id = [0x11; 32];
    let mut writer = RecipientWriter::new(Vec::new()).unwrap();
    writer
        .add_audience(Audience {
            id,
            key: &key,
            recipients: &[],
            context: b"file-1",
        })
        .unwrap();
    let mut bytes = vec![0x82, 0x81, 0x83, 1, 0x81, 0x58, 32];
    bytes.extend_from_slice(&ValueName::of(b"abc").digest);
    bytes.extend_from_slice(&[3, 0x43, b'a', b'b', b'c']);
    let original = bytes.clone();
    *bytes.last_mut().unwrap() ^= 1;
    assert!(matches!(
        PrivatePack::from_payload(&bytes),
        Err(ReadFailure::BlobDigest)
    ));
    let pack = PrivatePack::from_payload(&original).unwrap();
    let raw = InnerFrame {
        kind: InnerKind::Pack,
        content: &[0x82, 1, 3],
        payload: &original,
    };
    for kind in [InnerKind::Pack, InnerKind::Members] {
        assert!(matches!(
            writer.add_sealed(&id, InnerFrame { kind, ..raw }, || panic!(
                "raw index or pack spent a use"
            )),
            Err(SealedWriteError::PackLayout)
        ));
    }
    let mut use_count = 0;
    writer
        .add_private_packs(&id, std::slice::from_ref(&pack), || {
            let used = use_count;
            use_count += 1;
            Ok(used)
        })
        .unwrap();
    assert_eq!(use_count, 2);
    assert!(matches!(
        writer.add_private_packs(&id, &[pack], || panic!(
            "already indexed run spent another use"
        )),
        Err(SealedWriteError::PackLayout)
    ));
    writer
        .add_signed_commit_with_mode(&[], CompositeSigning::Deterministic)
        .unwrap();
    let wire = writer.into_inner();
    assert!(wire.starts_with(&crate::v2::snapshot::transport::HEADER));
    let key = std::array::from_fn(|i| i as u8);
    let inputs = crate::v2::sealing::SealingInputs::new(
        &[crate::v2::sealing::SegmentInput { id, key: &key }],
        &[],
    )
    .unwrap();
    let crate::v2::ReadGraph::Second(graph) = crate::v2::read_with_inputs(
        &wire,
        crate::v2::ReadLimits::default(),
        &crate::v2::SignatureInputs::default(),
        Some(&inputs),
    )
    .unwrap() else {
        panic!("expected a generation 2 segment")
    };
    assert!(graph.frame_failures.is_empty());
    assert_eq!(graph.sealed_member_findings, []);
    assert_eq!(graph.frame_wire.len(), 4);
}
