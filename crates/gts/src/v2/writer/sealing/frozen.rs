// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The frozen sealing vector, which a registry 2 writer produces: the public
//! constructor writes registry 3, so only unit tests open registry 2. This
//! module reproduces the frozen registry 2 vector.

use super::{Audience, RecipientWriter, SealedWriteError};
use crate::v2::{
    CompositeSigning, PrivatePack, ReadFailure, ValueName,
    sealing::{InnerFrame, InnerKind, SegmentKey},
};

/// P8 13: a registry 2 writer reproduces the frozen member index vector
/// byte for byte, refuses raw index and pack layouts, and spends the key uses
/// the vector fixes.
#[test]
fn private_packs_write_the_frozen_member_index_vector() {
    let key = SegmentKey::from_bytes(std::array::from_fn(|i| i as u8));
    let id = [0x11; 32];
    let mut writer = RecipientWriter::open(Vec::new(), 2).unwrap();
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
    assert_eq!(
        writer.into_inner(),
        include_bytes!("../../../../tests/fixtures/v2/P8/p8-seal-kat.bin")
    );
}
