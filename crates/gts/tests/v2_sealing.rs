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
fn registered_seal_reopens_the_frozen_inner_frame_with_admitted_storage() {
    use purrdf_gts::v2::{
        FrameField, Header, Item, PayloadBudget, PayloadCapacity, PayloadRefusal, ReadCapacity,
        ReadFailure,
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
    let stored = ciphertext.len() as u64;
    let budget_for = |limit| {
        PayloadBudget::new(PayloadCapacity {
            stored_bytes_per_frame: limit,
            ..ReadCapacity::default().payload
        })
    };
    let mut short = budget_for(stored - 1);
    assert!(matches!(
        key.open_frame(address, synthetic, ciphertext, h.registry_version(), &mut short, |_| ()),
        Err(ReadFailure::PayloadRefusal(PayloadRefusal::StoredSize(length))) if length == stored
    ));
    assert_eq!(short.charged(), 0);
    let mut budget = budget_for(stored);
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
        Err(ReadFailure::Seal(SealError::Commitment))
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
    assert!(matches!(rejected, Err(ReadFailure::Seal(SealError::Aead))));
}

#[test]
fn sealing_preserves_the_inner_grammar_and_key_reservation_causes() {
    use purrdf_gts::v2::{
        MalformedReason, WireError,
        sealing::{InnerFrame, InnerKind, SealAddress, SealError, SegmentKey},
    };
    use std::{error::Error, io};

    let key = SegmentKey::from_bytes([7; 32]);
    let address = SealAddress {
        opener: &[3; 32],
        key_id: &[4; 32],
        context: b"example",
        index: 0,
        ordinal: 1,
    };
    let valid = InnerFrame {
        kind: InnerKind::EmptyGraphs,
        content: &[0x81, 0x00],
        payload: &[0x81, 0x80],
    };
    assert!(matches!(
        key.seal_frame(address, valid, || Ok(1 << 32)),
        Err(SealError::Usage)
    ));
    let refusal = key
        .seal_frame(address, valid, || {
            Err(io::ErrorKind::PermissionDenied.into())
        })
        .unwrap_err();
    assert!(
        matches!(&refusal, SealError::Reservation(cause) if cause.kind() == io::ErrorKind::PermissionDenied)
    );
    assert!(refusal.source().unwrap().is::<io::Error>());
    let invalid = InnerFrame {
        content: &[0x80],
        ..valid
    };
    let rejected = key
        .seal_frame(address, invalid, || {
            panic!("malformed content cannot reserve a use")
        })
        .unwrap_err();
    assert!(matches!(
        rejected,
        SealError::Inner(WireError {
            reason: MalformedReason::WrongLength,
            offset: 0
        })
    ));
    assert!(rejected.source().unwrap().is::<WireError>());
}

/// Each paired vector has one keys frame and one sealed frame. The P7 result
/// supplies the two item positions and the verdict independently of this reader.
fn check_inner_case(wire: &[u8], manifest: &str) {
    use purrdf_gts::v2::{
        FrameField, Header, Item, MalformedReason, PayloadBudget, PayloadDamage, ReadCapacity,
        ReadFailure,
        sealing::{InnerKind, SealAddress, SegmentKey},
    };
    use purrdf_lex::cbor::{self, Value, head};
    let manifest = json::read(manifest).unwrap();
    let case = &manifest["cases"][0];
    let report = hex::decode(case["read_result"].as_str().unwrap()).unwrap();
    let decoded = cbor::decode(&report, cbor::Limits::default()).unwrap();
    fn array(v: &Value) -> &[Value] {
        v.as_array().unwrap()
    }
    let n = |v: &Value| usize::try_from(v.as_integer().unwrap()).unwrap();
    let file = array(&array(&decoded)[6]);
    let [segment] = array(&file[1]) else {
        panic!("expected one segment")
    };
    let segment = array(segment);
    let header = Header::decode(Item::first(&wire[n(&segment[1])..]).unwrap().unwrap()).unwrap();
    let [table, sealed] = array(&segment[16]) else {
        panic!("expected keys and seal")
    };
    let envelope = |frame: &Value| {
        Item::first(&wire[n(&array(frame)[1])..])
            .unwrap()
            .unwrap()
            .frame()
            .unwrap()
            .unwrap()
    };
    let table = envelope(table);
    let table = head::read_bytes(&mut table.field(FrameField::Payload)).unwrap();
    let table = cbor::decode(table, cbor::Limits::default()).unwrap();
    let entry = array(&array(&array(&table)[0])[0]);
    let source = &case["read"]["sealing_input"]["segment_keys"][0];
    assert_eq!(
        entry[0].as_bytes().unwrap(),
        &bytes::<32>(&source["key_id"])
    );
    let key = SegmentKey::from_bytes(bytes(&source["segment_key"]));
    let seal = envelope(sealed);
    let fields = cbor::decode(seal.field(FrameField::Content), cbor::Limits::default()).unwrap();
    let fields = array(&fields);
    let address = SealAddress {
        opener: &header.identifier().unwrap(),
        key_id: entry[0].as_bytes().unwrap().try_into().unwrap(),
        context: entry[2].as_bytes().unwrap(),
        index: fields[0].as_integer().unwrap().try_into().unwrap(),
        ordinal: fields[1].as_integer().unwrap().try_into().unwrap(),
    };
    let opened = key.open_frame(
        address,
        fields[2].as_bytes().unwrap().try_into().unwrap(),
        head::read_bytes(&mut seal.field(FrameField::Payload)).unwrap(),
        header.registry_version(),
        &mut PayloadBudget::new(ReadCapacity::default().payload),
        |inner| inner.kind,
    );
    let frame = array(sealed);
    if array(&frame[8]).len() == 1 && n(&array(&frame[8])[0]) == 1 {
        assert_eq!(opened.unwrap(), InnerKind::Pack);
    } else {
        let [finding] = array(&frame[10]) else {
            panic!("expected one rejection")
        };
        let finding = array(finding);
        let expected = (n(&finding[0]), n(&array(&finding[1])[1]));
        let actual = match opened.unwrap_err() {
            ReadFailure::Wire(e) => (
                7,
                match e.reason {
                    MalformedReason::WrongLength => 5,
                    MalformedReason::OutOfRange => 6,
                    MalformedReason::NotDeterministic => 3,
                    other => panic!("unexpected inner grammar violation {other:?}"),
                },
            ),
            ReadFailure::PayloadDamage(PayloadDamage::DecodeFailed(_)) => (13, 16),
            other => panic!("unexpected inner diagnosis {other:?}"),
        };
        assert_eq!(actual, expected, "{}", manifest["name"].as_str().unwrap());
    }
}

#[test]
fn frozen_inner_frames_follow_grammar_padding_and_payload_precedence() {
    macro_rules! check {
        ($name:literal) => {
            check_inner_case(
                include_bytes!(concat!("fixtures/v2/P8/", $name, ".bin")),
                include_str!(concat!("fixtures/v2/P8/", $name, ".json")),
            );
        };
    }
    check!("p8-inner-precedence");
    check!("p8-inner-external-length");
    check!("p8-inner-grammar");
    check!("p8-inner-payload");
    check!("p8-padding");
}
