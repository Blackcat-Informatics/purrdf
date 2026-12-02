// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! GTS P8 primitive, recipient wrapping and sealed state known answers.

use purrdf_gts::v2::sealing::{RecipientPublicKey, RecipientSecretKey};
use purrdf_hash::hex;
use purrdf_lex::json;

fn bytes<const N: usize>(v: &json::Value) -> [u8; N] {
    hex::decode(v.as_str().unwrap())
        .unwrap()
        .try_into()
        .unwrap()
}

#[test]
fn xwing_matches_the_draft_encapsulation_and_decapsulation() {
    let fixture = json::read(include_str!("fixtures/v2/P8/xwing-kat.json")).unwrap();
    for case in fixture["cases"].as_array().unwrap() {
        let secret = RecipientSecretKey::from_seed(&bytes(&case["seed"]));
        let public = RecipientPublicKey::from_bytes(&bytes(&case["pk"])).unwrap();
        assert_eq!(secret.public_key(), &public);
        assert_eq!(public.identifier(), bytes(&case["recipient_key_id"]));
        let (ciphertext, shared) = public.encapsulate(&bytes(&case["eseed"]));
        assert_eq!(ciphertext, bytes(&case["ct"]));
        assert_eq!(*shared, bytes(&case["ss"]));
        assert_eq!(*secret.decapsulate(&ciphertext), *shared);
        let mut invalid = *public.as_bytes();
        invalid[..2].copy_from_slice(&[0xff, 0x0f]);
        assert_eq!(
            RecipientPublicKey::from_bytes(&invalid).unwrap_err().value,
            4095
        );
        let mut changed = ciphertext;
        changed[0] ^= 1;
        assert_ne!(*secret.decapsulate(&changed), *shared);
    }
}

#[test]
fn hpke_opens_and_reproduces_the_frozen_segment_key_wrap() {
    use purrdf_gts::v2::sealing::{SegmentKey, WrappedKey};
    let fixture = json::read(include_str!("fixtures/v2/P8/p8-wrap-kat.json")).unwrap();
    let case = &fixture["cases"][0];
    let recipient = RecipientSecretKey::from_seed(&bytes(
        &case["read"]["sealing_input"]["recipient_keys"][0]["seed"],
    ));
    let result = &case["result"];
    let info = hex::decode(result["info"].as_str().unwrap()).unwrap();
    let opener = info[3..35].try_into().unwrap();
    let target = info[72..104].try_into().unwrap();
    let seed = std::array::from_fn(|i| 0x80 + i as u8);
    let original = SegmentKey::from_bytes(bytes(&result["unwrapped_sk"]));
    let frozen = WrappedKey {
        encapsulation: bytes(&result["encapsulation"]),
        wrapped: bytes(&result["wrapped"]),
    };
    assert_eq!(
        recipient
            .public_key()
            .wrap(opener, target, &original, &seed)
            .unwrap(),
        frozen
    );
    let opened = recipient.unwrap_key(opener, target, &frozen).unwrap();
    assert_eq!(
        recipient
            .public_key()
            .wrap(opener, target, &opened, &seed)
            .unwrap(),
        frozen
    );
    assert!(recipient.unwrap_key(opener, &[0xff; 32], &frozen).is_err());
}

#[test]
fn registered_seal_reopens_the_frozen_inner_frame_and_rejects_invalid_writer_input() {
    use purrdf_gts::v2::{
        FrameField, Header, Item, PayloadBudget, ReadCapacity,
        sealing::{InnerFrame, InnerKind, SealAddress, SealError, SegmentKey},
    };
    use purrdf_lex::cbor::head;
    let mut wire = include_bytes!("fixtures/v2/P8/p8-seal-kat.bin").as_slice();
    let header = Item::first(wire).unwrap().unwrap();
    let h = Header::decode(header).unwrap();
    let opener = h.identifier().unwrap();
    wire = &wire[header.bytes().len()..];
    let keys = Item::first(wire).unwrap().unwrap();
    wire = &wire[keys.bytes().len()..];
    let sealed = Item::first(wire)
        .unwrap()
        .unwrap()
        .frame()
        .unwrap()
        .unwrap();
    let address = SealAddress {
        opener: &opener,
        key_id: &[0x11; 32],
        context: b"file-1",
        index: 0,
        ordinal: 1,
    };
    let synthetic = sealed.field(FrameField::Content)[5..].try_into().unwrap();
    let ciphertext = head::read_bytes(&mut sealed.field(FrameField::Payload)).unwrap();
    let key = SegmentKey::from_bytes(std::array::from_fn(|i| i as u8));
    let mut budget = PayloadBudget::new(ReadCapacity::default().payload);
    let result = key
        .open_frame(
            address,
            synthetic,
            ciphertext,
            h.registry_version(),
            &mut budget,
            |opened| {
                assert_eq!(opened.kind, InnerKind::Pack);
                key.seal_frame(
                    address,
                    InnerFrame {
                        kind: opened.kind,
                        content: opened.content,
                        payload: &opened.payload,
                    },
                    || Ok((1 << 32) - 1),
                )
                .unwrap()
            },
        )
        .unwrap();
    assert_eq!(result.ciphertext, ciphertext);
    assert_eq!(&result.synthetic, synthetic);
    assert_eq!(budget.charged(), 44);
    let mut altered = *synthetic;
    altered[31] ^= 1;
    let rejected = key.open_frame(
        address,
        &altered,
        ciphertext,
        h.registry_version(),
        &mut budget,
        |_| panic!("a failed commitment cannot release content"),
    );
    assert!(matches!(
        rejected,
        Err(purrdf_gts::v2::ReadFailure::Seal(SealError::Commitment))
    ));
    let mut altered = ciphertext.to_vec();
    altered[0] ^= 1;
    let rejected = key.open_frame(
        address,
        synthetic,
        &altered,
        h.registry_version(),
        &mut budget,
        |_| panic!("failed authentication cannot release content"),
    );
    assert!(matches!(
        rejected,
        Err(purrdf_gts::v2::ReadFailure::Seal(SealError::Aead))
    ));
    let valid = InnerFrame {
        kind: InnerKind::EmptyGraphs,
        content: &[0x81, 0x00],
        payload: &[0x81, 0x80],
    };
    assert!(matches!(
        key.seal_frame(address, valid, || Ok(1 << 32)),
        Err(SealError::Usage)
    ));
    let invalid = InnerFrame {
        kind: InnerKind::Pack,
        content: &[],
        payload: &[],
    };
    assert!(
        key.seal_frame(address, invalid, || panic!(
            "malformed content cannot reserve a use"
        ))
        .is_err()
    );
}
