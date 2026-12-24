// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P1, P2 and P5 results when the reader opens no segment.

use super::super::{Frozen, hex, prefix, proofs};
use super::{
    FileEnd, Json, SignatureInputs, WholeFileRead, read_core_with_file_outcome, read_limits, text,
};
use crate::v2::{
    FileFinding, UnopenedFile,
    proof::file,
    read::file_findings::{TORN_TAIL, UNDELIMITABLE_INPUT},
};
use purrdf_lex::cbor;

type Fields = Vec<(&'static str, Json)>;

fn report(input: &UnopenedFile<'_>) -> Json {
    let mut wire = Vec::new();
    input.write_read_result(&mut wire).unwrap();
    Json::String(hex::encode(&wire))
}

fn reading(bytes: &[u8], finding: FileFinding) -> Json {
    let mut wire = Vec::new();
    finding.write(&mut wire).unwrap();
    let encoded = cbor::decode(&wire, cbor::Limits::DEFAULT).unwrap();
    let [code, reason, subject, position, offset, length, count] = prefix::array(&encoded) else {
        panic!("seven P7 finding fields")
    };
    for empty in [reason, subject, position, count] {
        assert_eq!(prefix::optional(empty), None);
    }
    let code = prefix::uint(code);
    let (name, severity) = match code {
        1 => ("empty_input", "fatal"),
        2 => ("not_this_format", "fatal"),
        3 => ("unsupported_generation", "fatal"),
        UNDELIMITABLE_INPUT => ("undelimitable_input", "fatal"),
        TORN_TAIL => ("torn_tail", "warning"),
        _ => panic!("unexpected file finding {code}"),
    };
    let mut fields = vec![("code", Json::from(name))];
    for (key, extent) in [("offset", offset), ("length", length)] {
        if let Some(value) = prefix::optional(extent) {
            fields.push((key, Json::from(value)));
        }
    }
    let reading = Json::object([
        ("input_hex", Json::String(hex::encode(bytes))),
        ("input_length", Json::from(bytes.len())),
        (
            "reader_registry_version",
            Json::from(crate::v2::REGISTRY_VERSION),
        ),
        ("findings", Json::array([Json::object(fields)])),
        (
            "expected_finding_bytes",
            Json::array([Json::String(hex::encode(&wire))]),
        ),
    ]);
    Json::object([
        ("code", Json::from(code)),
        ("reason", Json::Null),
        ("severity", Json::from(severity)),
        ("readings", Json::array([reading])),
    ])
}

fn depth(input: &UnopenedFile<'_>) -> Json {
    let FileFinding::ItemCount(refusal) = input.finding() else {
        panic!("missing depth refusal")
    };
    assert!(refusal.nesting);
    assert_eq!(input.end(), FileEnd::NotRead);
    let finding = Json::array([
        Json::from("exceeds_capacity"),
        Json::from("nesting_depth"),
        Json::object([
            ("offset", Json::from(refusal.offset)),
            ("length", Json::from(refusal.length)),
            ("count", Json::from(refusal.limit + 1)),
        ]),
    ]);
    Json::object([
        ("file", Json::array([finding])),
        ("end", Json::from("not_read")),
    ])
}

pub(super) fn observe(frozen: &Frozen, job: &Json, case: &Json, bytes: &[u8]) -> Fields {
    let limits = read_limits(&case["capacity"]);
    let signatures = SignatureInputs::default();
    let inspect = |source: &[u8]| {
        let WholeFileRead::Unopened(result) =
            read_core_with_file_outcome(source, limits, &signatures, None).unwrap()
        else {
            panic!("unexpected segment")
        };
        assert!(result.recovery_finding().is_none());
        assert!(result.framing_before_failure().is_none());
        result
    };
    let input = inspect(bytes);
    let mut fields = vec![("read_result", report(&input))];
    let id = text(&job["id"]);
    let result = if id.starts_with("P2/finding__") {
        reading(bytes, input.finding())
    } else if id == "P1/nesting-wire.json#19" {
        depth(&input)
    } else {
        assert_eq!(id, "P5/proof-file-empty-source-empty-target.json#0");
        let companion = |key: &str| frozen.bytes(text(&job["references"][key]));
        let later = companion("later_file");
        fields.push(("later_read_result", report(&inspect(&later))));
        let inputs = file::ReadInputs {
            limits,
            signatures: &signatures,
            sealing: None,
        };
        let verified = file::verify(bytes, &later, inputs, &companion("proof_file")).unwrap();
        let mut record = Vec::new();
        verified.write(&mut record).unwrap();
        fields.push(("verify", Json::String(hex::encode(&record))));
        Json::object([("case", proofs::label(verified))])
    };
    fields.push(("result", result));
    fields
}
