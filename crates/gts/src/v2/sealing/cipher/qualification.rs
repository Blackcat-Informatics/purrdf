// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P8 standalone operations on the public known-answer inputs.

use super::{Aes256GcmSiv, SegmentKey, hmac};
use crate::v2::sealing::{RecipientInputError, RecipientPublicKey, RecipientSecretKey};
use purrdf_hash::hex;
use purrdf_lex::json::Value as Json;

pub(super) const AEAD: &str = "P8/p8-aead-kat.json";
pub(super) const MAC: &str = "P8/p8-hmac-kat.json";
pub(super) const SCHEDULE: &str = "P8/p8-key-schedule.json";
const WRAP: &str = "P8/p8-wrap-pk-length.json";
const XWING: &str = "P8/xwing-kat.json";

pub(in crate::v2) const ENTRIES: [&str; 5] = [AEAD, MAC, SCHEDULE, WRAP, XWING];

fn bytes(case: &Json, name: &str) -> Vec<u8> {
    hex::decode(case[name].as_str().unwrap()).unwrap()
}

fn fixed<const N: usize>(case: &Json, name: &str) -> [u8; N] {
    bytes(case, name).try_into().unwrap()
}

fn encoded(data: &[u8]) -> Json {
    Json::String(hex::encode(data))
}

type Fields = Vec<(&'static str, Json)>;

fn schedule(case: &Json) -> Fields {
    let salt = bytes(case, "salt");
    if case.get("segment_key").is_some() {
        assert_eq!(salt, [0; 32]);
        assert_eq!(bytes(case, "info_aead"), [0x82, 1, 1]);
        assert_eq!(bytes(case, "info_commit"), [0x82, 1, 2]);
        let raw = fixed(case, "segment_key");
        let key = SegmentKey::from_bytes(raw);
        return vec![
            ("prk", encoded(&*hmac(&salt, &[&raw]))),
            ("k_aead", encoded(&*key.aead)),
            ("k_commit", encoded(&*key.commitment)),
        ];
    }
    // RFC 5869 Appendix A.1 and A.3 both request two blocks, truncated to 42 bytes.
    let prk = hmac(&salt, &[&bytes(case, "ikm")]);
    let info = bytes(case, "info");
    let length = usize::try_from(case["length"].as_u64().unwrap()).unwrap();
    assert_eq!(length, 42);
    let first = hmac(&*prk, &[&info, &[1]]);
    let second = hmac(&*prk, &[&*first, &info, &[2]]);
    let output = [&first[..], &second[..length - first.len()]].concat();
    vec![("prk", encoded(&*prk)), ("okm", encoded(&output))]
}

fn wrap_request(request: &Json) -> Json {
    assert_eq!(request["operation"].as_str(), Some("wrap"));
    let length = usize::try_from(request["recipient_public_key_length"].as_u64().unwrap()).unwrap();
    assert_eq!(
        request["recipient_public_key"],
        Json::from(format!("bytes of {length} zero octets"))
    );
    let bytes = vec![0; length];
    // Admission must fail before any recipient entry can be constructed.
    let recipient = RecipientPublicKey::try_from(bytes.as_slice());
    assert_eq!(recipient, Err(RecipientInputError::Length(length)));
    Json::object([
        ("error_of_the_wrap_call", Json::from(recipient.is_err())),
        ("entry_written", Json::from(recipient.is_ok())),
    ])
}

pub(in crate::v2) fn observe(entry: &str, case: &Json) -> Fields {
    match entry {
        MAC => vec![(
            "hmac_sha256",
            encoded(&*hmac(&bytes(case, "key"), &[&bytes(case, "message")])),
        )],
        SCHEDULE => schedule(case),
        AEAD => {
            let cipher = Aes256GcmSiv::new(&fixed(case, "key"));
            let mut data = bytes(case, "plaintext");
            let tag = cipher
                .encrypt_in_place_detached(&fixed(case, "nonce"), &bytes(case, "aad"), &mut data)
                .unwrap();
            data.extend_from_slice(&tag);
            vec![("result", encoded(&data))]
        }
        WRAP => vec![("result", wrap_request(&case["writer_request"]))],
        XWING => {
            let recipient = RecipientSecretKey::from_seed(&fixed(case, "seed"));
            let public =
                RecipientPublicKey::try_from(recipient.public_key().as_bytes().as_slice()).unwrap();
            let (ciphertext, shared) = public.encapsulate(&fixed(case, "eseed"));
            assert_eq!(*recipient.decapsulate(&ciphertext), *shared);
            vec![
                ("pk", encoded(public.as_bytes())),
                ("ct", encoded(&ciphertext)),
                ("ss", encoded(&*shared)),
                ("recipient_key_id", encoded(&public.identifier())),
            ]
        }
        _ => panic!("unknown standalone P8 operation {entry}"),
    }
}
