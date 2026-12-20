// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Plain P7 stream-point observations for the selected prefix cases.

use purrdf_lex::{cbor, json::Value as Json};

use crate::v2::read::file_findings::TORN_TAIL;

pub(super) fn array(value: &cbor::Value) -> &[cbor::Value] {
    value.as_array().expect("P7 record array")
}

pub(super) fn uint(value: &cbor::Value) -> u64 {
    u64::try_from(value.as_integer().expect("P7 record integer").get())
        .expect("P7 record unsigned integer")
}

fn optional_uint(value: &cbor::Value) -> Json {
    match array(value) {
        [tag] if uint(tag) == 1 => Json::Null,
        [tag, value] if uint(tag) == 2 => Json::from(uint(value)),
        other => panic!("unsupported P7 unsigned option: {other:?}"),
    }
}

fn finding(value: &cbor::Value) -> Json {
    let [code, reason, subject, position, offset, length, count] = array(value) else {
        panic!("invalid P7 finding: {value:?}");
    };
    assert_eq!(
        array(subject).len(),
        1,
        "unsupported prefix finding subject"
    );
    assert_eq!(
        uint(&array(subject)[0]),
        1,
        "unsupported prefix finding subject"
    );
    let name = match uint(code) {
        TORN_TAIL => "torn_tail",
        17 => "uncommitted_tail",
        other => panic!("unsupported prefix finding code {other}: {value:?}"),
    };
    Json::array([
        Json::from(name),
        optional_uint(reason),
        optional_uint(position),
        optional_uint(count),
        optional_uint(offset),
        optional_uint(length),
    ])
}

fn frame(value: &cbor::Value) -> Json {
    let [position, _, _, _, link, _, _, _, fold, _, findings] = array(value) else {
        panic!("invalid P7 frame: {value:?}");
    };
    let link = match uint(link) {
        1 => "linked",
        2 => "healed",
        3 => "broken",
        other => panic!("unknown P7 frame link {other}"),
    };
    let fold = match array(fold) {
        [code] if uint(code) == 1 => "folded",
        [code] if uint(code) == 2 => "not_content",
        other => panic!("unsupported prefix frame fold: {other:?}"),
    };
    Json::object([
        ("position", Json::from(uint(position))),
        ("link", Json::from(link)),
        ("fold", Json::array([Json::from(fold)])),
        ("findings", Json::array(array(findings).iter().map(finding))),
    ])
}

fn segment(value: &cbor::Value) -> Json {
    let [ordinal, .., frames, findings] = array(value) else {
        panic!("invalid P7 segment: {value:?}");
    };
    Json::object([
        ("ordinal", Json::from(uint(ordinal))),
        ("findings", Json::array(array(findings).iter().map(finding))),
        ("frames", Json::array(array(frames).iter().map(frame))),
    ])
}

pub(super) fn details(report: &[u8]) -> [(&'static str, Json); 3] {
    let report = cbor::decode(report, cbor::Limits::default()).expect("encoded native P7 report");
    let [_, _, _, _, _, _, body] = array(&report) else {
        panic!("invalid P7 report");
    };
    let [tag, segments, findings, ..] = array(body) else {
        panic!("invalid P7 second-generation report body: {body:?}");
    };
    assert_eq!(uint(tag), 2, "expected P7 second-generation report");
    [
        ("tag", Json::from("second_generation")),
        (
            "file_findings",
            Json::array(array(findings).iter().map(finding)),
        ),
        ("segments", Json::array(array(segments).iter().map(segment))),
    ]
}
