// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Standalone COSE consumers must be able to open existing encrypted objects.

use purrdf_gts::cose::{
    Encrypt0Error, decrypt0, decrypt0_with_protected, encrypt0, encrypt0_with_protected,
};
use purrdf_gts::wire;
use purrdf_lex::cbor::{self, Integer, Value};

#[test]
fn standalone_cose_decryption_authenticates_the_exact_plaintext() {
    let key = [37; 32];
    for plaintext in [b"".as_slice(), b"an existing encrypted checkpoint"] {
        // These two fixture inputs have distinct lengths and therefore IVs.
        let iv = [u8::try_from(plaintext.len()).unwrap(); 12];
        let blob = encrypt0(plaintext, "recipient", &key, &iv);
        let opened = decrypt0(&blob, |kid| (kid == "recipient").then_some(key)).unwrap();
        assert_eq!(opened, plaintext);
        assert_eq!(decrypt0(&blob, |_| None), Err(Encrypt0Error::MissingKey));
        assert_eq!(
            decrypt0(&blob, |_| Some([38; 32])),
            Err(Encrypt0Error::AuthFailed)
        );
        let mut tampered = blob;
        *tampered.last_mut().unwrap() ^= 1;
        assert_eq!(
            decrypt0(&tampered, |_| Some(key)),
            Err(Encrypt0Error::AuthFailed)
        );
    }
    assert_eq!(decrypt0(&[], |_| Some(key)), Err(Encrypt0Error::Malformed));
}

#[test]
fn standalone_decryption_opens_the_frozen_encrypt0_vector() {
    let fixture = frozen_fixture();
    assert_eq!(
        encrypt0(&fixture.plaintext, &fixture.kid, &fixture.key, &fixture.iv),
        fixture.blob
    );
    assert_eq!(
        encrypt0_with_protected(
            &fixture.plaintext,
            &fixture.kid,
            &fixture.key,
            &fixture.iv,
            &[]
        )
        .unwrap(),
        fixture.blob
    );
    let plaintext = decrypt0(&fixture.blob, |found| {
        (found == fixture.kid).then_some(fixture.key)
    })
    .unwrap();
    assert_eq!(plaintext, fixture.plaintext);
}

struct Fixture {
    blob: Vec<u8>,
    key: [u8; 32],
    kid: String,
    plaintext: Vec<u8>,
    iv: [u8; 12],
}

fn frozen_fixture() -> Fixture {
    let vector =
        purrdf_lex::json::read(include_str!("../../../vectors/encrypt0/basic.json")).unwrap();
    let bytes = |field: &str| purrdf_hash::hex::decode(vector[field].as_str().unwrap()).unwrap();
    Fixture {
        blob: bytes("cose"),
        key: bytes("key").try_into().unwrap(),
        kid: vector["kid"].as_str().unwrap().into(),
        plaintext: bytes("plaintext"),
        iv: bytes("iv").try_into().unwrap(),
    }
}

#[test]
fn protected_headers_match_frozen_vectors_and_open_through_both_public_paths() {
    for source in [
        include_str!("../../../vectors/encrypt0/integer.json"),
        include_str!("../../../vectors/encrypt0/text.json"),
        include_str!("../../../vectors/encrypt0/alg-collision.json"),
    ] {
        let vector = purrdf_lex::json::read(source).unwrap();
        let bytes =
            |field: &str| purrdf_hash::hex::decode(vector[field].as_str().unwrap()).unwrap();
        let extra = cbor::decode(&bytes("extra_protected"), cbor::Limits::DEFAULT)
            .unwrap()
            .into_map()
            .unwrap();
        let key = bytes("key").try_into().unwrap();
        let iv = bytes("iv").try_into().unwrap();
        let plaintext = bytes("plaintext");
        let kid = vector["kid"].as_str().unwrap();
        let sealed = encrypt0_with_protected(&plaintext, kid, &key, &iv, &extra);
        if vector.get("error").is_some() {
            assert_eq!(vector["error"].as_str(), Some("malformed"));
            assert_eq!(sealed, Err(Encrypt0Error::Malformed));
            continue;
        }
        let blob = bytes("cose");
        assert_eq!(sealed.unwrap(), blob);
        let opened = decrypt0_with_protected(&blob, |found| (found == kid).then_some(key)).unwrap();
        assert_eq!(opened.plaintext, plaintext);
        let mut expected = vec![(Value::from(1), Value::from(3))];
        expected.extend(extra);
        let mut expected = Value::Map(expected);
        expected.canonicalize();
        assert_eq!(Value::Map(opened.protected), expected);
        assert_eq!(decrypt0(&blob, |_| Some(key)).unwrap(), plaintext);
    }
}

#[test]
fn protected_metadata_and_its_original_spelling_are_authenticated_before_return() {
    let key = [91; 32];
    let blob = encrypt0_with_protected(
        b"secret",
        "recipient",
        &key,
        &[92; 12],
        &[(Value::from("object"), Value::from("original"))],
    )
    .unwrap();
    assert_eq!(
        decrypt0_with_protected(&blob, |_| None),
        Err(Encrypt0Error::MissingKey)
    );
    assert_eq!(
        decrypt0_with_protected(&blob, |_| Some([90; 32])),
        Err(Encrypt0Error::AuthFailed)
    );
    let original = envelope_parts(&blob);
    let protected = original[0].as_bytes().unwrap();
    let mut equivalent = protected.to_vec();
    assert_eq!(equivalent[1], 1);
    equivalent.splice(1..2, [0x18, 1]);
    assert_eq!(
        cbor::decode(protected, cbor::Limits::DEFAULT).unwrap(),
        cbor::decode(&equivalent, cbor::Limits::DEFAULT).unwrap()
    );
    let mut changed = original.clone();
    changed[0] = Value::Bytes(equivalent);
    assert_eq!(
        decrypt0_with_protected(&encode_envelope(changed), |_| Some(key)),
        Err(Encrypt0Error::AuthFailed)
    );
    let mut map = cbor::decode(protected, cbor::Limits::DEFAULT)
        .unwrap()
        .into_map()
        .unwrap();
    map.iter_mut()
        .find(|(label, _)| label.as_text() == Some("object"))
        .unwrap()
        .1 = Value::from("tampered");
    let mut changed = original;
    changed[0] = Value::Bytes(wire::canonical(&Value::Map(map)));
    assert_eq!(
        decrypt0_with_protected(&encode_envelope(changed), |_| Some(key)),
        Err(Encrypt0Error::AuthFailed)
    );
    let mut changed = blob;
    *changed.last_mut().unwrap() ^= 1;
    assert_eq!(
        decrypt0_with_protected(&changed, |_| Some(key)),
        Err(Encrypt0Error::AuthFailed)
    );
}

#[test]
fn protected_header_labels_types_and_critical_references_have_admitted_neighbours() {
    let key = [93; 32];
    let invalid = [
        vec![(Value::from(1), Value::from(3))],
        vec![(Value::from(4), Value::Bytes(vec![]))],
        vec![(Value::from(5), Value::Bytes(vec![0; 12]))],
        vec![(Value::from(6), Value::Bytes(vec![0]))],
        vec![(Value::Bool(true), Value::Null)],
        vec![
            (Value::from(-70_000), Value::Null),
            (Value::from(-70_000), Value::from(1)),
        ],
        vec![
            (Value::from("object"), Value::Null),
            (Value::from("object"), Value::from(1)),
        ],
        vec![(Value::from(3), Value::Bool(true))],
        vec![(Value::from(2), Value::Array(vec![]))],
        vec![(Value::from(2), Value::Array(vec![Value::from("missing")]))],
        vec![(
            Value::from(2),
            Value::Array(vec![Value::from(1), Value::from(1)]),
        )],
        vec![(Value::from(2), Value::Array(vec![Value::Null]))],
    ];
    for extra in invalid {
        assert_eq!(
            encrypt0_with_protected(b"data", "recipient", &key, &[0; 12], &extra),
            Err(Encrypt0Error::Malformed)
        );
    }
    let valid = [
        vec![
            (Value::Integer(Integer::MIN), Value::Null),
            (Value::Integer(Integer::MAX), Value::Bytes(vec![0, 255])),
        ],
        vec![(Value::from("1"), Value::from("application label"))],
        vec![(Value::from(3), Value::from("application/cbor"))],
        vec![
            (Value::from("profile"), Value::from("urn:profile")),
            (Value::from(2), Value::Array(vec![Value::from("profile")])),
        ],
    ];
    for (index, extra) in valid.into_iter().enumerate() {
        let iv = [u8::try_from(index).unwrap(); 12];
        let sealed = encrypt0_with_protected(b"data", "recipient", &key, &iv, &extra).unwrap();
        let opened = decrypt0_with_protected(&sealed, |_| Some(key)).unwrap();
        assert_eq!(opened.plaintext, b"data");
        for entry in extra {
            assert!(opened.protected.contains(&entry));
        }
    }
    // New authenticated-map opening refuses ambiguous/invalid protected maps;
    // the existing opaque protected-byte reader retains its separate contract.
    let baseline = encrypt0(b"data", "recipient", &key, &[5; 12]);
    for map in [
        vec![
            (Value::from(1), Value::from(3)),
            (Value::from(1), Value::from(3)),
        ],
        vec![(Value::from(1), Value::from(2))],
        vec![(Value::Bool(true), Value::Null)],
    ] {
        let mut parts = envelope_parts(&baseline);
        parts[0] = Value::Bytes(wire::encode(&Value::Map(map)));
        assert_eq!(
            decrypt0_with_protected(&encode_envelope(parts), |_| panic!(
                "invalid protected key lookup"
            )),
            Err(Encrypt0Error::Malformed)
        );
    }
}

#[test]
fn protected_header_authoring_and_opening_share_the_decoder_depth_boundary() {
    let key = [94; 32];
    // The map holding the nested arrays and the null leaf are two items of
    // the depth.
    for depth in [
        cbor::Limits::DEFAULT.max_depth - 2,
        cbor::Limits::DEFAULT.max_depth - 1,
    ] {
        let mut nested = Value::Null;
        for _ in 0..depth {
            nested = Value::Array(vec![nested]);
        }
        let sealed = encrypt0_with_protected(
            b"bounded",
            "recipient",
            &key,
            &[95; 12],
            &[(Value::from("nested"), nested)],
        );
        if depth == cbor::Limits::DEFAULT.max_depth - 1 {
            assert_eq!(sealed, Err(Encrypt0Error::Malformed));
        } else {
            let opened = decrypt0_with_protected(&sealed.unwrap(), |_| Some(key)).unwrap();
            assert_eq!(opened.plaintext, b"bounded");
        }
    }
}

fn envelope_parts(blob: &[u8]) -> [Value; 3] {
    let mut value = cbor::decode(blob, cbor::Limits::DEFAULT).unwrap();
    let Value::Tag(16, body) = &mut value else {
        panic!("fixture must be tagged COSE_Encrypt0");
    };
    let parts = body
        .take()
        .into_array()
        .expect("fixture must contain an array");
    parts.try_into().unwrap()
}

fn encode_envelope(parts: [Value; 3]) -> Vec<u8> {
    wire::encode(&Value::Tag(16, Box::new(Value::Array(parts.into()))))
}

fn headers(parts: &mut [Value; 3]) -> &mut Vec<(Value, Value)> {
    let Value::Map(headers) = &mut parts[1] else {
        panic!("fixture must contain an unprotected header map");
    };
    headers
}

fn set_header(parts: &mut [Value; 3], label: i64, value: Value) {
    let (_, found) = headers(parts)
        .iter_mut()
        .find(|(key, _)| *key == Value::Integer(label.into()))
        .unwrap();
    *found = value;
}

#[test]
fn standalone_decryption_rejects_every_truncated_envelope_before_key_lookup() {
    let fixture = frozen_fixture();
    for length in 0..fixture.blob.len() {
        assert_eq!(
            decrypt0(&fixture.blob[..length], |_| panic!(
                "truncated envelope key lookup"
            )),
            Err(Encrypt0Error::Malformed),
            "encoded length {length}"
        );
    }
}

#[test]
fn standalone_decryption_rejects_malformed_fields_before_key_lookup() {
    let fixture = frozen_fixture();
    let parts = envelope_parts(&fixture.blob);
    let mut malformed = vec![
        Value::Null,
        Value::Bytes(Vec::new()),
        Value::Array(Vec::new()),
        Value::Array(parts[..2].to_vec()),
        Value::Array([parts.to_vec(), vec![Value::Null]].concat()),
    ];
    for index in 0..3 {
        let mut changed = parts.clone();
        changed[index] = Value::Text("wrong type".into());
        malformed.push(Value::Array(changed.into()));
    }
    for label in [4, 5] {
        let mut missing = parts.clone();
        headers(&mut missing).retain(|(key, _)| *key != Value::Integer(label.into()));
        malformed.push(Value::Array(missing.into()));
        let mut wrong_type = parts.clone();
        set_header(&mut wrong_type, label, Value::Text("wrong type".into()));
        malformed.push(Value::Array(wrong_type.into()));
    }
    let mut invalid_kid = parts;
    set_header(&mut invalid_kid, 4, Value::Bytes(vec![0xff]));
    malformed.push(Value::Array(invalid_kid.into()));
    for value in malformed {
        assert_eq!(
            decrypt0(&wire::encode(&value), |_| panic!(
                "malformed envelope key lookup"
            )),
            Err(Encrypt0Error::Malformed),
            "{value:?}"
        );
    }
}

#[test]
fn standalone_decryption_requires_a_twelve_byte_nonce() {
    let fixture = frozen_fixture();
    for length in [0, 1, 11, 13, 16] {
        let mut parts = envelope_parts(&fixture.blob);
        set_header(&mut parts, 5, Value::Bytes(vec![0; length]));
        assert_eq!(
            decrypt0(&encode_envelope(parts), |_| Some(fixture.key)),
            Err(Encrypt0Error::Malformed),
            "nonce length {length}"
        );
    }
}

#[test]
fn standalone_decryption_rejects_ciphertexts_without_a_complete_authentication_tag() {
    let fixture = frozen_fixture();
    for length in 0..16 {
        let mut parts = envelope_parts(&fixture.blob);
        parts[2] = Value::Bytes(vec![0; length]);
        assert_eq!(
            decrypt0(&encode_envelope(parts), |_| Some(fixture.key)),
            Err(Encrypt0Error::AuthFailed),
            "ciphertext length {length}"
        );
    }
}

#[test]
fn standalone_decryption_authenticates_the_original_protected_header_encoding() {
    let fixture = frozen_fixture();
    let mut parts = envelope_parts(&fixture.blob);
    // Both maps mean {1: 3}, but the replacement encodes label 1 over two bytes.
    // Authentication binds the original bytes, not a re-encoded equivalent map.
    assert_eq!(parts[0], Value::Bytes(vec![0xa1, 0x01, 0x03]));
    parts[0] = Value::Bytes(vec![0xa1, 0x18, 0x01, 0x03]);
    assert_eq!(
        decrypt0(&encode_envelope(parts), |_| Some(fixture.key)),
        Err(Encrypt0Error::AuthFailed)
    );
}

#[test]
fn standalone_decryption_authenticates_every_nonce_byte() {
    let fixture = frozen_fixture();
    for index in 0..12 {
        let mut parts = envelope_parts(&fixture.blob);
        let (_, Value::Bytes(nonce)) = headers(&mut parts)
            .iter_mut()
            .find(|(key, _)| *key == Value::Integer(5.into()))
            .unwrap()
        else {
            panic!("fixture nonce must be bytes");
        };
        nonce[index] ^= 1;
        assert_eq!(
            decrypt0(&encode_envelope(parts), |_| Some(fixture.key)),
            Err(Encrypt0Error::AuthFailed),
            "nonce byte {index}"
        );
    }
}

#[test]
fn standalone_decryption_authenticates_every_ciphertext_and_tag_byte() {
    let fixture = frozen_fixture();
    for index in 0..fixture.plaintext.len() + 16 {
        let mut parts = envelope_parts(&fixture.blob);
        let Value::Bytes(ciphertext) = &mut parts[2] else {
            panic!("fixture ciphertext must be bytes");
        };
        ciphertext[index] ^= 1;
        assert_eq!(
            decrypt0(&encode_envelope(parts), |_| Some(fixture.key)),
            Err(Encrypt0Error::AuthFailed),
            "ciphertext/tag byte {index}"
        );
    }
}

#[test]
fn standalone_decryption_accepts_untagged_and_indefinite_length_envelopes() {
    let fixture = frozen_fixture();
    let parts = envelope_parts(&fixture.blob);
    let untagged = wire::encode(&Value::Array(parts.clone().into()));
    let mut indefinite = vec![0x9f];
    for part in parts {
        indefinite.extend(wire::encode(&part));
    }
    indefinite.push(0xff);
    for blob in [untagged, indefinite] {
        assert_eq!(
            decrypt0(&blob, |_| Some(fixture.key)).unwrap(),
            fixture.plaintext
        );
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn fresh_key() -> [u8; 32] {
    let mut key = [0; 32];
    getrandom::fill(&mut key).expect("test encryption randomness");
    key
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn standalone_decryption_passes_recipient_identity_to_the_key_resolver_verbatim() {
    let key = fresh_key();
    let plaintext = b"binary\0plaintext\xff";
    for (index, kid) in ["", " recipient ", "recipient\0key", "鍵/🐈"]
        .into_iter()
        .enumerate()
    {
        // Distinct fixture nonces for each encryption under this key.
        let iv = [u8::try_from(index).unwrap(); 12];
        let blob = encrypt0(plaintext, kid, &key, &iv);
        let calls = std::cell::Cell::new(0);
        let opened = decrypt0(&blob, |found| {
            calls.set(calls.get() + 1);
            assert_eq!(found, kid);
            Some(key)
        });
        assert_eq!(opened.unwrap(), plaintext);
        assert_eq!(calls.get(), 1);
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn standalone_decryption_preserves_binary_plaintext_across_block_and_length_boundaries() {
    let key = fresh_key();
    for (index, length) in [1, 15, 16, 17, 255, 256, 257, 4095, 4096, 4097, 65536]
        .into_iter()
        .enumerate()
    {
        let plaintext: Vec<u8> = (0..=255).cycle().take(length).collect();
        let iv = [u8::try_from(index).unwrap(); 12];
        let blob = encrypt0(&plaintext, "binary", &key, &iv);
        assert_eq!(
            decrypt0(&blob, |_| Some(key)).unwrap(),
            plaintext,
            "plaintext length {length}"
        );
    }
}
