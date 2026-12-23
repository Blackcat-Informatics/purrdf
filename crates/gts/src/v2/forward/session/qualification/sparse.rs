// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P7 sparse queries, including the holder transcript and decoded byte charge.

use super::{Json, Selection, array, digest, hex, limits, run_selection, text, uint};
use crate::v2::{
    RangeContent, RangeGraph, RangeQuery, RangeTarget, RangeTerm, ReadLimits, Row, Term,
    read_range_with_limits,
};

fn plain_items(graph: &RangeGraph) -> Json {
    let iri = |id| {
        let Some(RangeTerm::Resolved(Term::Iri(value))) = graph.term(id) else {
            panic!("plain sparse fixture requires resolved IRI terms");
        };
        Json::object([("iri", Json::from(value.as_ref()))])
    };
    Json::array(graph.rows.iter().map(|row| {
        let Row::Quad([subject, predicate, object], name) = row.row else {
            panic!("plain sparse fixture requires quads");
        };
        Json::object([
            ("subject", iri(subject)),
            ("predicate", iri(predicate)),
            ("object", iri(object)),
            ("graph", name.map_or(Json::Null, iri)),
        ])
    }))
}

/// The admission job specifies only type runs. Exercise both index grammars
/// with those runs, empty directories and no content digest.
fn admission(id: &str, suite: &str, case: &Json, measured: &str) -> Json {
    use crate::v2::RangeReason;
    use purrdf_lex::cbor::{Value, encode};

    let mut count = 0;
    let runs = Value::Array(
        array(&case["type_runs"])
            .iter()
            .map(|run| {
                let [kind, length] = array(run) else {
                    panic!("type run")
                };
                count += uint(length);
                Value::Array(vec![uint(kind).into(), uint(length).into()])
            })
            .collect(),
    );
    let empty = Value::Array(Vec::new());
    let mut outcome = None;
    for index in array(&case["indexes"]) {
        let structural = match text(index) {
            "structural_index" => true,
            "index" => false,
            other => panic!("unexpected index {other}"),
        };
        let mut fields = vec![runs.clone(), empty.clone()];
        if !structural {
            fields.push(Value::Array(vec![
                0.into(),
                0.into(),
                0.into(),
                empty.clone(),
            ]));
        }
        fields.push(Value::Bytes(vec![0; crate::v2::DIGEST_LENGTH]));
        if !structural {
            fields.push(Value::Array(vec![1.into()]));
        }
        fields.push(empty.clone());
        let payload = encode(&Value::Array(fields));
        let result = crate::v2::sparse::admit_sparse_claims(&payload, structural, count);
        if let Some(earlier) = outcome.replace(result) {
            assert_eq!(earlier, result, "index forms disagree");
        }
    }
    let (status, reason) = match outcome {
        Some(Err(RangeReason::Sealed)) => ("unknown", "sealed"),
        other => panic!("{id}: unexpected sparse admission {other:?}"),
    };
    Json::object([
        ("id", Json::from(id)),
        ("suite_sha256", Json::from(suite)),
        ("input_sha256", Json::from(measured)),
        ("range_status", Json::from(status)),
        ("reason", Json::from(reason)),
    ])
}

pub(super) fn observe(job: &Json, suite: &str, case: &Json, bytes: &[u8], measured: &str) -> Json {
    let id = text(&job["id"]);
    if case.get("type_runs").is_some() {
        return admission(id, suite, case, measured);
    }
    let read = &case["read"];
    assert_eq!(
        uint(&read["registry_version"]),
        crate::v2::REGISTRY_VERSION,
        "{id}"
    );
    for key in [
        "profiles",
        "trusted_keys",
        "held_keys",
        "sealing_input",
        "marks",
    ] {
        assert!(
            match read.get(key) {
                None | Some(Json::Null) => true,
                Some(items) => array(items).is_empty(),
            },
            "{id}: unsupported {key}"
        );
    }
    let failure = read
        .get("read_failure")
        .map(|details| (uint(&details["offset"]), uint(&details["length"])));
    let request = &case["query"];
    let [kind, value] = array(&request["target"]) else {
        panic!("{id}: invalid target");
    };
    let unit;
    let target = match text(kind) {
        "unit" => {
            unit = hex::decode(text(value)).expect("unit digest");
            RangeTarget::Unit(&unit)
        }
        "graph" => RangeTarget::Graph(match value {
            Json::Null => None,
            name => Some(text(name)),
        }),
        other => panic!("{id}: unknown target {other}"),
    };
    let query = RangeQuery {
        segment_end: uint(&request["segment_end"]),
        target,
        suppression: request["suppression"].as_bool().expect("suppression"),
    };
    assert_eq!(text(&case["capacity"]["access"]), "sparse", "{id}");
    let (second_generation, work, labelling) = limits(&case["capacity"]);
    let limits = ReadLimits {
        second_generation,
        work,
        labelling: Some(labelling),
        ..ReadLimits::default()
    };
    let mut ranges = Vec::new();
    let answer = read_range_with_limits(bytes.len() as u64, query, limits, |offset, into| {
        let length = into.len() as u64;
        ranges.push(Json::array([Json::from(offset), Json::from(length)]));
        if Some((offset, length)) == failure {
            return Err(std::io::Error::other("scheduled holder refusal"));
        }
        let start = usize::try_from(offset).unwrap();
        into.copy_from_slice(&bytes[start..start + into.len()]);
        Ok(())
    })
    .unwrap_or_else(|error| panic!("{id}: {error}"));
    let mut record = Vec::new();
    answer.write_answer(&mut record).unwrap();
    let mut fields = vec![
        ("id", Json::from(id)),
        ("suite_sha256", Json::from(suite)),
        ("input_sha256", Json::from(measured)),
        ("answer", Json::from(hex::encode(&record).as_str())),
        ("ranges", Json::array(ranges)),
        ("charged", Json::from(answer.charged)),
    ];
    for field in array(&job["fields"]) {
        let result = match (text(field), &answer.outcome) {
            ("answer" | "ranges" | "charged", _) => continue,
            ("items_plain", Ok(RangeContent::Graph(graph))) => plain_items(graph),
            ("values", Ok(RangeContent::Units(units))) => Json::array(units.iter().map(|unit| {
                Json::object([
                    ("length", Json::from(unit.bytes.len() as u64)),
                    ("sha256", Json::from(digest(&unit.bytes).as_str())),
                ])
            })),
            _ => panic!("{id}: missing sparse content for {field:?}"),
        };
        fields.push((text(field), result));
    }
    Json::object(fields)
}

#[test]
#[ignore = "requires the authenticated external GTS suite and sparse job list"]
fn registry_three_sparse_observations() {
    run_selection(Selection::Sparse);
}
