// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
//! Read P6 §6.1 verification records directly from a measured P7 file.
use super::prefix::{array, optional, uint};
use purrdf_hash::hex;
use purrdf_lex::{
    cbor::{self, Value},
    json::Value as Json,
};

use super::framing::label;

fn signature(table: &Json, record: &Value) -> Json {
    let [status, why, algorithm, key, first, end, authenticated] = array(record) else {
        panic!("P6 signature result")
    };
    Json::array([
        label(table, "signature_status", uint(status)),
        optional(why).map_or(Json::Null, |n| label(table, "reason", n)),
        Json::from(uint(algorithm)),
        Json::String(hex::encode(key.as_bytes().unwrap())),
        Json::from(uint(first)),
        Json::from(uint(end)),
        Json::from(authenticated.as_bool().unwrap()),
    ])
}

pub(super) fn frames(report: &Value) -> impl Iterator<Item = &[Value]> {
    let file = array(&array(report)[6]);
    assert_eq!(uint(&file[0]), 2);
    array(&file[1])
        .iter()
        .flat_map(|segment| array(&array(segment)[16]))
        .map(array)
}

fn results(table: &Json, report: &Value) -> Vec<Json> {
    frames(report)
        .flat_map(|frame| array(&frame[7]))
        .map(|s| signature(table, s))
        .collect()
}

pub(super) fn fold(table: &Json, frame: &[Value]) -> Json {
    let [tag, rest @ ..] = array(&frame[8]) else {
        panic!("P2 frame fold")
    };
    let mut values = vec![label(table, "fold_state", uint(tag))];
    if let [why] = rest {
        values.push(label(table, "opaque_reason", uint(why)));
    }
    Json::object([("fold", Json::array(values))])
}

pub(super) fn requested(job: &Json) -> bool {
    super::text(&job["id"]).starts_with("P6/")
        && matches!(super::array(&job["fields"]),[a,b] if super::text(a)=="read_result" && super::text(b)=="result")
}

// P6-54 applies before signing. Measure bytes added by the actual writer
// with a nonempty signer set, regardless of the reader's two capacities.
fn cosign(input: &[u8], case: &Json) -> Json {
    use crate::cose::{SigningKeyRef, composite};
    use crate::v2::{
        CoSignError, CompositeSigning, ReadLimits, SignatureInputs,
        append_cosigned_commit_with_inputs,
    };
    let (second_generation, work, labelling) = super::limits(&case["capacity"]);
    let mut file = input.to_vec();
    let signer = composite::SigningKey::from_bytes(&[7; 64]).unwrap();
    let result = append_cosigned_commit_with_inputs(
        &mut file,
        &[SigningKeyRef::Composite(&signer)],
        CompositeSigning::Deterministic,
        ReadLimits {
            second_generation,
            work,
            labelling: Some(labelling),
            ..ReadLimits::default()
        },
        &SignatureInputs::default(),
        None,
    );
    let Err(CoSignError::Registry(version)) = result else {
        panic!("P6-54 admission: {result:?}")
    };
    let (header, _) = cbor::decode_prefix(input, cbor::Limits::DEFAULT).unwrap();
    assert_eq!(version.get(), uint(&array(&header)[2]));
    assert_eq!(file, input);
    let added = &file[input.len()..];
    Json::object([("appended", Json::String(hex::encode(added)))])
}

// P6-52 requires arrival order to have no effect. Submit both orders
// to the writer's ordering step and read the resulting frame each time.
fn ordered(table: &Json, case: &Json, input: &[u8], reverse: bool) -> Json {
    let (_, used) = cbor::decode_prefix(input, cbor::Limits::DEFAULT).unwrap();
    let mut frame = cbor::decode_deterministic(&input[used..], cbor::Limits::DEFAULT).unwrap();
    let list = frame.as_array_mut().unwrap()[10].as_array_mut().unwrap();
    assert_eq!(list.len(), 3);
    if reverse {
        list.reverse();
    }
    crate::v2::writer::order_composite(list, |row| {
        let fields = array(row);
        assert_eq!(uint(&fields[0]), crate::v2::signature::COMPOSITE);
        fields[1].as_bytes().unwrap().try_into().unwrap()
    })
    .unwrap();
    let mut file = input[..used].to_vec();
    file.extend(cbor::encode(&frame));
    let report = super::registry::report(case, &file).unwrap();
    let native = cbor::decode_deterministic(&report, cbor::Limits::DEFAULT).unwrap();
    Json::array(results(table, &native))
}

pub(super) fn observe(
    table: &Json,
    job: &Json,
    case: &Json,
    input: &[u8],
) -> Vec<(&'static str, Json)> {
    let id = super::text(&job["id"]);
    let name = id
        .strip_prefix("P6/")
        .unwrap()
        .split_once(".json#")
        .unwrap()
        .0;
    let wire = super::registry::report(case, input).unwrap();
    let report = cbor::decode_deterministic(&wire, cbor::Limits::DEFAULT).unwrap();
    let value = match name {
        "cosign-capacity-spent" | "cosign-item-limit" => cosign(input, case),
        "sig-list-order" => Json::object([
            ("ABC", ordered(table, case, input, false)),
            ("CBA", ordered(table, case, input, true)),
        ]),
        "cov-not-valid" | "sig-record-valid" => {
            Json::object([("results", Json::array(results(table, &report)))])
        }
        _ if name.starts_with("sig-grammar-") => {
            let mut records = frames(&report);
            let frame = records.next().unwrap();
            assert!(records.next().is_none());
            fold(table, frame)
        }
        _ => {
            let mut list = results(table, &report);
            assert_eq!(list.len(), 1, "{id}");
            let one = list.pop().unwrap();
            if matches!(
                name,
                "composite-ed25519-key-only" | "composite-key-mismatch-ed25519"
            ) {
                one
            } else {
                Json::object([("result", one)])
            }
        }
    };
    vec![
        ("read_result", Json::String(hex::encode(&wire))),
        ("result", value),
    ]
}
