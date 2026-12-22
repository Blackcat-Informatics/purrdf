// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P6 public signature examples and P7 records with no generation 2 input file.

use super::super::{Frozen, Json, array, cbor, digest, hex, key_id, limits, text, uint};
use crate::cose::composite;
use crate::v2::{
    ContainerCheck, ProfileCheck, ProfileViolation, ReadLimits, ReadWork, SignatureInputs,
    StreamCheck, WHOLE_PROFILE_CAPABILITIES,
    read::report_header::{ReportAccess, write_capacity},
    read_core_with_file_outcome, secure,
    signature::{COMPOSITE, key_identifier, signature_message},
};

type Fields = Vec<(&'static str, Json)>;

fn encoded(field: &'static str, bytes: &[u8]) -> Fields {
    vec![
        (field, Json::from(hex::encode(bytes))),
        ("length", Json::from(bytes.len() as u64)),
    ]
}

pub(super) fn profile(case: &Json) -> Fields {
    let input = &case["finding"];
    let subject = &input["subject"];
    let check = match text(&case["label"]) {
        "stream" => ProfileCheck::Stream(StreamCheck::ParityMissing),
        "container" => ProfileCheck::Container(ContainerCheck::DanglingAuxiliary),
        other => panic!("unknown profile example {other}"),
    };
    assert_eq!(check.profile() as u64, uint(&subject["profile"]));
    assert_eq!(check.number(), uint(&subject["check"]));
    assert!(input["offset"].is_null() && input["length"].is_null());
    let violation = ProfileViolation {
        segment: 0,
        check,
        position: input["position"].as_u64(),
        offset: None,
        length: None,
        count: Some(uint(&input["count"])),
    };
    encoded(
        "encoded_hex",
        &crate::v2::read::report_file::encode_violation(&violation),
    )
}

// A documentation example describes a reader selected by the caller. It
// makes no capability claim for the reader running this comparison.
pub(super) fn claim(case: &Json) -> Fields {
    let input = &case["record"];
    let mut bytes = vec![0x86];
    let number = |buf: &mut Vec<_>, n| cbor::head::write_head(buf, 0, n).unwrap();
    number(&mut bytes, uint(&input["readers"]["value"]));
    assert_eq!(
        uint(&input["registry_version"]),
        crate::v2::REGISTRY_VERSION
    );
    number(&mut bytes, crate::v2::REGISTRY_VERSION);
    let profiles = array(&input["profiles"]);
    cbor::head::write_head(&mut bytes, 4, profiles.len() as u64).unwrap();
    for selection in profiles {
        let profile = WHOLE_PROFILE_CAPABILITIES
            .iter()
            .find(|p| p.profile as u64 == uint(&selection["profile"]))
            .unwrap();
        assert_eq!(u64::from(profile.checks), uint(&selection["checks"]));
        bytes.push(0x82);
        number(&mut bytes, profile.profile as u64);
        number(&mut bytes, u64::from(profile.checks));
    }
    let capacity = &input["capacity"];
    assert_eq!(text(&capacity["access"]), "whole");
    let (read, work, labelling) = limits(capacity);
    write_capacity(&mut bytes, read, labelling, work, ReportAccess::Whole).unwrap();
    for field in ["writes_canonical", "holds_reference_encoder"] {
        bytes.extend(cbor::encode(&cbor::Value::Bool(
            input[field].as_bool().unwrap(),
        )));
    }
    encoded("claim_hex", &bytes)
}

pub(super) fn empty(case: &Json, input: &[u8]) -> Fields {
    assert_eq!(input, []);
    let policy = &case["policy"];
    for field in [
        "version",
        "frame_scope",
        "sealed_content",
        "tail",
        "checkpoint_kind",
    ] {
        assert_eq!(uint(&policy[field]), 1);
    }
    let required = array(&policy["required_key_ids"])
        .iter()
        .map(key_id)
        .collect::<Vec<_>>();
    let algorithms = array(&policy["acceptable_algorithms"])
        .iter()
        .map(uint)
        .collect::<Vec<_>>();
    let policy = secure::Policy::strict(&required, &algorithms);
    let checkpoint = key_id(&case["checkpoint"]);
    let limits = ReadLimits {
        work: ReadWork {
            labelling_units: u64::MAX,
            cryptographic_units: u64::MAX,
        },
        ..ReadLimits::default()
    };
    let keys = SignatureInputs::default();
    let mut report = Vec::new();
    read_core_with_file_outcome(input, limits, &keys, None)
        .unwrap()
        .write_read_result(&mut report, |_| unreachable!())
        .unwrap();
    let observation = secure::observe_whole(input, limits, &keys, None, policy).unwrap();
    let mut decision = Vec::new();
    observation
        .observation()
        .judge(Some(input), &checkpoint)
        .unwrap()
        .write(&mut decision)
        .unwrap();
    let identity = observation.identity();
    vec![
        ("read_result", Json::from(hex::encode(&report))),
        ("acceptance_result", Json::from(hex::encode(&decision))),
        ("observed_length", Json::from(identity.length)),
        ("observed_digest", Json::from(hex::encode(&identity.digest))),
    ]
}

pub(super) fn identifier(public: &[u8]) -> Fields {
    let preimage = cbor::encode(&cbor::Value::Array(vec![
        cbor::Value::from(COMPOSITE),
        cbor::Value::Bytes(public.to_vec()),
    ]));
    let key = key_identifier(COMPOSITE, public);
    assert_eq!(
        key,
        purrdf_hash::blake3::derive_key("gts2 key id", &preimage)
    );
    let head = &preimage[..preimage.len() - public.len()];
    vec![(
        "result",
        Json::object([
            ("preimage_head", Json::from(hex::encode(head))),
            ("preimage_length", Json::from(preimage.len() as u64)),
            ("key_id", Json::from(hex::encode(&key))),
        ]),
    )]
}

pub(super) fn signature(frozen: &Frozen, job: &Json, case: &Json) -> Fields {
    let signer = &case["signer"];
    assert_eq!(uint(&signer["algorithm"]), COMPOSITE);
    let seed = hex::decode(text(&signer["private_key"])).unwrap();
    let signing = composite::SigningKey::from_bytes(&seed).unwrap();
    let public = signing.verifying_key();
    let bytes = public.to_bytes();
    let refs = &job["references"];
    assert_eq!(
        bytes.as_slice(),
        frozen.bytes(text(&refs["public_key_file"]))
    );
    let key = key_identifier(COMPOSITE, &bytes);
    let input = &case["subject_fields"];
    let header = key_id(&input["header_identifier"]);
    let frame = key_id(&input["frame_identifier"]);
    let subject = cbor::encode(&cbor::Value::Array(vec![
        cbor::Value::from(COMPOSITE),
        cbor::Value::Bytes(key.to_vec()),
        cbor::Value::Bytes(header.to_vec()),
        cbor::Value::Bytes(frame.to_vec()),
    ]));
    let message = signature_message(COMPOSITE, &key, &header, &frame);
    assert_eq!(
        message,
        purrdf_hash::blake3::derive_key("gts2 signature subject", &subject)
    );
    let representative = composite::representative(&message);
    let value = signing.sign_deterministic(&message).unwrap();
    public.verify(&message, &value).unwrap();
    let value = value.to_bytes();
    assert!(value.as_slice() == frozen.bytes(text(&refs["value_file"])));
    let hash = Json::from(digest(&value));
    let result = Json::object([
        ("subject", Json::from(hex::encode(&subject))),
        ("message", Json::from(hex::encode(&message))),
        ("m_prime", Json::from(hex::encode(&representative))),
        ("value_length", Json::from(value.len() as u64)),
        ("value_sha256", hash.clone()),
    ]);
    vec![("result", result), ("value_sha256", hash)]
}
