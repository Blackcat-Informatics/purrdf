// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Compare the complete registry and exercise its frame and dictionary columns.

mod rows;
use super::super::prefix::{array, optional, uint};
use super::{Json, hex, report, text};
use crate::v2::{FrameField, FrameType, Header, Item, REGISTRY_VERSION};
use purrdf_lex::cbor::{self, Value};

fn additions(rows: &[(&str, u64, u64)], enums: &Json, contexts: &Json) -> Json {
    Json::object(rows.iter().map(|&(name, start, end)| {
        let selected = (start..=end).map(|code| {
            let key = code.to_string();
            let label = if name == "hash_context" {
                &contexts[key.as_str()]["label"]
            } else {
                &enums[name][key.as_str()]
            };
            (key, label.clone())
        });
        (name, Json::object(selected))
    }))
}

fn finding_fields(enums: &Json) -> [Json; 3] {
    let mut severity = Vec::new();
    let mut fields = Vec::new();
    let mut allowed = Vec::new();
    for (i, &(level, required, reasons)) in rows::FINDINGS.iter().enumerate() {
        let key = (i + 1).to_string();
        let name = text(&enums["finding_code"][key.as_str()]);
        severity.push((
            key,
            Json::object([("label", Json::from(name)), ("severity", Json::from(level))]),
        ));
        fields.push((name, Json::from(required)));
        if !reasons.is_empty() {
            allowed.push((
                name,
                Json::array(
                    reasons
                        .iter()
                        .map(|code| enums["reason"][code.to_string().as_str()].clone()),
                ),
            ));
        }
    }
    [
        Json::object(severity),
        Json::object(fields),
        Json::object(allowed),
    ]
}

fn labels() -> Json {
    Json::object(rows::ENUMERATIONS.iter().map(|&(name, start, values)| {
        let entries = values
            .split_ascii_whitespace()
            .enumerate()
            .map(|(i, label)| ((start + i as u64).to_string(), Json::from(label)));
        (name, Json::object(entries))
    }))
}

fn expected_tables() -> Json {
    let enums = labels();
    let [severity, fields, allowed] = finding_fields(&enums);
    let contexts = Json::object(rows::CONTEXTS.iter().enumerate().map(
        |(i, &(label, spelling))| {
            let digest = purrdf_hash::blake3::derive_key(spelling, b"abc");
            (
                (i + 1).to_string(),
                Json::object([
                    ("label", Json::from(label)),
                    ("spelling", Json::from(spelling)),
                    ("digest_of_616263", Json::String(hex::encode(&digest))),
                ]),
            )
        },
    ));
    let registry = core::num::NonZeroU64::new(REGISTRY_VERSION).unwrap();
    let columns = Json::object(
        (1_u64..)
            .map_while(|code| FrameType::from_registry(code, registry))
            .map(|kind| {
                let code = (kind as u64).to_string();
                let name = enums["frame_type"][code.as_str()].clone();
                (
                    code,
                    Json::object([
                        ("label", name),
                        ("critical", Json::Bool(kind.critical())),
                        ("transparent", Json::Bool(kind.transparent())),
                    ]),
                )
            }),
    );
    let assignments = Json::array(
        rows::ASSIGNMENTS
            .iter()
            .map(|&(name, version, kind, codes)| {
                Json::array([name, version, kind, codes, "assigned"].map(Json::from))
            }),
    );
    let precedence = Json::array(
        [2, 6, 5, 1, 4, 8, 7, 9, 3].map(|n| enums["opaque_reason"][n.to_string().as_str()].clone()),
    );
    let suppress = Json::object(
        rows::FINDINGS[27]
            .2
            .iter()
            .enumerate()
            .map(|(i, &code)| ((i + 1).to_string(), Json::from(code))),
    );
    let conditions = Json::object([
        (
            "exceeds_capacity",
            Json::object([("p", Json::from("P2-82"))]),
        ),
        (
            "profile_violation",
            Json::object([("polc", Json::from("P2-48"))]),
        ),
    ]);
    Json::object([
        ("assignment_log", assignments),
        ("conditional_fields", conditions),
        ("fields_present", fields),
        ("finding_severity", severity),
        ("frame_type_columns", columns),
        (
            "hash_algorithm_digest_length",
            Json::object([("1", Json::from(crate::v2::DIGEST_LENGTH))]),
        ),
        ("opaque_reason_precedence", precedence),
        ("reasons", enums["reason"].clone()),
        ("reasons_allowed", allowed),
        ("registry_version", Json::from(REGISTRY_VERSION)),
        ("suppression_kind_reason_code", suppress),
        (
            "version_2_additions",
            additions(rows::SECOND, &enums, &contexts),
        ),
        (
            "version_3_additions",
            additions(rows::THIRD, &enums, &contexts),
        ),
        ("hash_contexts", contexts),
        ("enumerations", enums),
    ])
}

pub(super) fn compare(table: &Json, input: &[u8]) -> Json {
    let declared = expected_tables();
    let wanted = declared.as_object().unwrap();
    let found = table.as_object().unwrap();
    let different = wanted
        .iter()
        .filter(|(name, value)| found.get(name.as_str()) != Some(*value))
        .count();
    let extra = found
        .iter()
        .filter(|(name, _)| wanted.get(name.as_str()).is_none())
        .count();
    let len = |v: &Json| v.as_object().unwrap().len();
    let counts = |v: &Json| {
        Json::object(
            v.as_object()
                .unwrap()
                .iter()
                .map(|(k, values)| (k.as_str(), Json::from(len(values)))),
        )
    };
    let enums = &table["enumerations"];
    let contexts = &table["hash_contexts"];
    let matches = contexts
        .as_object()
        .unwrap()
        .iter()
        .filter(|(code, entry)| {
            declared["hash_contexts"]
                .get(code.as_str())
                .is_some_and(|item| item["digest_of_616263"] == entry["digest_of_616263"])
        })
        .count();
    let third = &table["version_3_additions"];
    let sums = third
        .as_object()
        .unwrap()
        .iter()
        .map(|(_, values)| len(values))
        .sum::<usize>();
    let compared = Json::object([
        ("enumeration_tables", Json::from(len(enums))),
        ("hash_contexts", Json::from(len(contexts))),
        ("hash_context_digests_equal", Json::from(matches)),
        ("severities", Json::from(len(&table["finding_severity"]))),
        ("reasons", Json::from(len(&table["reasons"]))),
        ("allowed_lists", Json::from(rows::FINDINGS.len())),
        ("field_rows", Json::from(len(&table["fields_present"]))),
        (
            "opaque_precedence",
            Json::from(table["opaque_reason_precedence"].as_array().unwrap().len()),
        ),
        (
            "assignment_log_rows",
            Json::from(table["assignment_log"].as_array().unwrap().len()),
        ),
        ("version_3_assignments", Json::from(sums)),
        (
            "frame_types",
            Json::from(len(&declared["frame_type_columns"])),
        ),
        ("profiles", Json::from(len(&enums["profile"]))),
    ]);
    Json::object([
        ("data_bytes", Json::from(input.len())),
        ("compared", compared),
        ("differences", Json::from(different + extra)),
        ("version_2_additions", counts(&table["version_2_additions"])),
        ("version_3_additions", counts(third)),
        ("signature_algorithm", enums["signature_algorithm"].clone()),
        (
            "signature_invalid_reasons",
            Json::array(rows::FINDINGS[39].2.iter().copied().map(Json::from)),
        ),
    ])
}

fn columns(input: &[u8], case: &Json, table: &Json) -> Json {
    let opener = Item::first(input).unwrap().unwrap();
    let anchor = Header::decode(opener).unwrap().identifier().unwrap();
    let start = opener.bytes().len();
    let run = |kind: FrameType, flip: bool| {
        let mut bytes = input.to_vec();
        let mut item = cbor::decode_deterministic(&bytes[start..], cbor::Limits::DEFAULT).unwrap();
        let Value::Array(fields) = &mut item else {
            panic!("frame")
        };
        fields[1] = Value::from(kind as u64);
        fields[2] = Value::Bool(kind.critical() ^ flip);
        fields[3] = Value::Bool(kind.transparent());
        bytes.truncate(start);
        bytes.extend(cbor::encode(&item));
        let frame = Item::first(&bytes[start..])
            .unwrap()
            .unwrap()
            .frame()
            .unwrap()
            .unwrap();
        let mut hash: purrdf_hash::blake3::Hasher = crate::v2::link::frame_hasher(&anchor);
        hash.update(frame.identity_fields());
        let identifier = hash.finalize();
        let Value::Array(fields) = &mut item else {
            panic!("frame")
        };
        fields[9] = Value::Bytes(identifier.as_bytes().to_vec());
        bytes.truncate(start);
        bytes.extend(cbor::encode(&item));
        let wire = report(case, &bytes).unwrap();
        let result = cbor::decode_deterministic(&wire, cbor::Limits::DEFAULT).unwrap();
        let file = array(&array(&result)[6]);
        let segment = array(&array(&file[1])[0]);
        let mut findings = Vec::new();
        for frame in array(&segment[16]) {
            findings.extend(array(array(frame).last().unwrap()));
        }
        findings.extend(array(&segment[17]));
        findings.extend(array(&file[2]));
        Json::array(findings.into_iter().map(|finding: &Value| {
            let fields = array(finding);
            let name = table["enumerations"]["finding_code"][uint(&fields[0]).to_string().as_str()]
                .clone();
            let why = optional(&fields[1]).map_or(Json::Null, |n| {
                table["reasons"][n.to_string().as_str()].clone()
            });
            Json::array([name, why])
        }))
    };
    Json::object((1..=16).map(|code| {
        let kind = FrameType::from_code(code).unwrap();
        let name = text(&table["frame_type_columns"][code.to_string().as_str()]["label"]);
        (name, Json::array([run(kind, false), run(kind, true)]))
    }))
}

fn members(value: &mut Value) -> &mut [Value] {
    let Value::Array(values) = value else {
        panic!("terms record")
    };
    values
}

// The companion returns registered run kinds, even for a probe of a
// literal form or a value kind inside one run.
pub(super) fn values(table: &Json, id: &str, input: &[u8], case: &Json) -> Json {
    use crate::v2::{ContentError, MalformedReason, terms::first_payload_fault};
    if id == "P2/registry__frame_type__columns.json#0" {
        return columns(input, case, table);
    }
    let mut tail = input;
    let frame = loop {
        let item = Item::first(tail).unwrap().unwrap();
        tail = &tail[item.bytes().len()..];
        if let Ok(Some(frame)) = item.frame()
            && frame.field(FrameField::FrameType) == [FrameType::Terms as u8]
        {
            break frame;
        }
    };
    let payload = cbor::decode(frame.field(FrameField::Payload), cbor::Limits::DEFAULT).unwrap();
    let bytes = payload.as_bytes().unwrap();
    let registry = core::num::NonZeroU64::new(REGISTRY_VERSION).unwrap();
    let mut parsed = cbor::decode_deterministic(bytes, cbor::Limits::DEFAULT).unwrap();
    let blocks = members(&mut members(&mut parsed)[0]);
    let runs = Json::array(
        blocks
            .iter()
            .map(|block| Json::from(uint(&array(block)[0]))),
    );
    let (code, tag) = match id {
        "P2/registry__literal_form__values.json#0" => {
            (5_u64, &mut members(&mut members(&mut blocks[1])[4])[3])
        }
        "P2/registry__term_kind__values.json#0" => (8, &mut members(&mut blocks[0])[0]),
        "P2/registry__value_kind__values.json#0" => (
            6,
            &mut members(&mut members(&mut members(&mut blocks[0])[1])[0])[0],
        ),
        _ => panic!("unknown registry operation {id}"),
    };
    *tag = Value::from(code);
    let bad = first_payload_fault(&cbor::encode(&parsed), registry);
    let refused = matches!(bad,Some(ContentError::Malformed(error)) if error.reason==MalformedReason::UnregisteredValue);
    Json::object([
        (
            "registered_kinds",
            if first_payload_fault(bytes, registry).is_none() {
                runs
            } else {
                Json::Null
            },
        ),
        (
            "bad_code",
            if refused {
                Json::from(code)
            } else {
                Json::Null
            },
        ),
    ])
}
