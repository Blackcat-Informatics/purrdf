// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Project the native P7 record into the finding vocabulary of P2 §5.

use super::{
    prefix::{array, optional, uint},
    text,
};
use purrdf_hash::hex;
use purrdf_lex::{
    cbor::{self, Value},
    json::Value as Json,
};

fn name(table: &Json, code: u64) -> &str {
    text(&table["enumerations"]["finding_code"][code.to_string().as_str()])
}

fn reason(table: &Json, code: u64) -> &str {
    text(&table["reasons"][code.to_string().as_str()])
}

/// P2 §10 example 6 asks for a selection of the §6.1 rows.
pub(super) fn reasons(table: &Json) -> Json {
    let rows = (1_u64..=12).chain([16, 53]).map(|code| {
        let label = reason(table, code);
        let allowed = table["reasons_allowed"].as_object().unwrap();
        let mut matched = table["enumerations"]["finding_code"]
            .as_object()
            .unwrap()
            .iter()
            .filter(|(_, value)| {
                allowed
                    .get(text(value))
                    .is_some_and(|group| group.as_array().unwrap().contains(&Json::from(label)))
            });
        let (key, qualified) = matched.next().expect("reason is assigned");
        assert!(matched.next().is_none());
        Json::object([
            ("label", Json::from(label)),
            ("code", Json::from(code)),
            (
                "qualifies",
                Json::array([Json::from(key.parse::<u64>().unwrap()), qualified.clone()]),
            ),
        ])
    });
    Json::object([("reasons", Json::array(rows))])
}

// The subject records of P2 §5 contain unsigned fields and nested options.
fn subject(value: &Value) -> Json {
    if let Some(values) = value.as_array() {
        Json::array(values.iter().map(subject))
    } else {
        Json::from(uint(value))
    }
}

fn project(table: &Json, finding: &Value) -> Json {
    let [code, why, context, position, offset, length, count] = array(finding) else {
        panic!("P2 finding")
    };
    let mut fields = vec![("code", Json::from(name(table, uint(code))))];
    if let Some(code) = optional(why) {
        fields.push(("reason", Json::from(reason(table, code))));
    }
    match array(context) {
        [tag] if uint(tag) == 1 => {}
        [tag, value] if uint(tag) == 2 => fields.push(("subject", subject(value))),
        _ => panic!("P2 finding subject"),
    }
    for (key, item) in [
        ("position", position),
        ("offset", offset),
        ("length", length),
        ("count", count),
    ] {
        if let Some(n) = optional(item) {
            fields.push((key, Json::from(n)));
        }
    }
    Json::object(fields)
}

// P7 §1.1 and §1.4. Preserve each list's order.
fn collect(file: &[Value]) -> Vec<&Value> {
    let [tag, segments, findings, _, _, _, _] = file else {
        panic!("generation 2 file result")
    };
    assert_eq!(uint(tag), 2);
    let mut out: Vec<_> = array(findings).iter().collect();
    for segment in array(segments) {
        let [.., frames, list] = array(segment) else {
            panic!("P7 segment")
        };
        out.extend(array(list));
        for frame in array(frames) {
            out.extend(array(array(frame).last().expect("P7 frame findings")));
        }
    }
    out
}

pub(in crate::v2::forward::session::qualification) fn all(table: &Json, wire: &[u8]) -> Json {
    let report = cbor::decode_deterministic(wire, cbor::Limits::DEFAULT).unwrap();
    let file = array(&array(&report)[6]);
    Json::array(collect(file).into_iter().map(|item| project(table, item)))
}

fn record(value: &Value) -> Json {
    Json::String(hex::encode(&cbor::encode(value)))
}

/// The printed octets come from the worked examples in P2 §10.
/// Read the relevant item from the actual P7 file.
fn example(number: &str, file: &[Value], findings: &[&Value]) -> Json {
    let none = || Value::Array(vec![Value::from(1_u8)]);
    let some = |v| Value::Array(vec![Value::from(2_u8), v]);
    let uint_value = |n: u8| some(Value::from(n));
    let (printed, code, why, subject, position, count) = match number {
        "1" => (
            "87118101810182020581018101820203",
            17,
            none(),
            none(),
            uint_value(5),
            uint_value(3),
        ),
        "4" => (
            "871829820218368202820302820203810181018101",
            41,
            uint_value(54),
            some(Value::Array(vec![Value::from(3_u8), Value::from(2_u8)])),
            uint_value(3),
            none(),
        ),
        "5" => (
            "87182d81018101820209810181018101",
            45,
            none(),
            none(),
            uint_value(9),
            none(),
        ),
        "7" => ("8402010000", 0, none(), none(), none(), none()),
        "8" => (
            "87181c82021822810182020c810181018101",
            28,
            uint_value(34),
            none(),
            uint_value(12),
            none(),
        ),
        _ => panic!("P2 example {number}"),
    };
    let mut fields = vec![("printed", Json::from(printed))];
    if number == "7" {
        let encoded = Value::Array([2_u8, 1, 0, 0].map(Value::from).to_vec());
        fields.push(("encoded", record(&encoded)));
        if encoded != file[4] {
            fields.push(("read", record(&file[4])));
        }
    } else {
        let item = Value::Array(vec![
            Value::from(code),
            why,
            subject,
            position,
            none(),
            none(),
            count,
        ]);
        fields.push(("encoded", record(&item)));
        let read = findings.iter().find(|item| uint(&array(item)[0]) == code);
        fields.push(("read", read.map_or(Json::Null, |v| record(v))));
    }
    Json::object(fields)
}

pub(super) fn observe(table: &Json, id: &str, input: &[u8], wire: &[u8]) -> Option<Json> {
    let document = id.strip_prefix("P2/")?.split_once(".json#")?.0;
    let report = cbor::decode_deterministic(wire, cbor::Limits::DEFAULT).unwrap();
    let [_, registry, _, _, _, _, file] = array(&report) else {
        panic!("P7 report")
    };
    let file = array(file);
    let findings = collect(file);
    if let Some(number) = document.strip_prefix("registry__example__") {
        return Some(example(number, file, &findings));
    }
    let requested = if let Some(finding) = document.strip_prefix("finding__") {
        finding.split("__").next().unwrap()
    } else if document.starts_with("registry__unknown__")
        || document.starts_with("registry__profile__")
        || document.starts_with("registry__version__")
    {
        // A registry case examines the primary field verdict. A
        // durability observation can precede it at segment scope.
        let mut relevant = findings
            .iter()
            .copied()
            .filter(|item| uint(&array(item)[0]) != 36);
        relevant
            .next()
            .map_or("", |target| name(table, uint(&array(target)[0])))
    } else {
        return None;
    };
    let matching: Vec<_> = findings
        .iter()
        .copied()
        .filter(|item| name(table, uint(&array(item)[0])) == requested)
        .collect();
    let first = matching.first().map(|item| array(item));
    let code = first.map(|row| uint(&row[0]));
    let why = first.and_then(|row| optional(&row[1]));
    let severity = code.map_or(Json::Null, |n| {
        table["finding_severity"][n.to_string().as_str()]["severity"].clone()
    });
    // The labelling probes request the refusals of the own and file
    // folds. The independent P7 record keeps all segment findings.
    let listed = if requested == "labelling_refused" {
        &matching
    } else {
        &findings
    };
    let reading = Json::object([
        ("input_hex", Json::String(hex::encode(input))),
        ("input_length", Json::from(input.len())),
        ("reader_registry_version", Json::from(uint(registry))),
        (
            "findings",
            Json::array(listed.iter().map(|item| project(table, item))),
        ),
        (
            "expected_finding_bytes",
            Json::array(matching.into_iter().map(record)),
        ),
    ]);
    Some(Json::object([
        ("code", code.map_or(Json::Null, Json::from)),
        ("reason", why.map_or(Json::Null, Json::from)),
        ("severity", severity),
        ("readings", Json::array([reading])),
    ]))
}
