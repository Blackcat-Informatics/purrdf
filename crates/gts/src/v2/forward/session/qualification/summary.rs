// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Named P5 claims from the specified read and its retained evidence.

use super::{Event, Json, Stream, array, hex, text, uint};
use crate::v2::forward::{FrameFold, OpaqueReason, RowValue, TermValue, TypedRow, Value};
use crate::v2::{
    FrameRecordFinding, FrameType, Header, Item, MalformedReason, PayloadBudget, ReadGraph,
    ReadLimits, Row, SegmentVerifier, SignatureInputs, SummaryBound, SummaryClaim, SummaryTest,
    TermKey, read_with_limits_and_signature_inputs,
};

pub(super) const ENTRY: &str = "P5/segment-summary.json";

pub(super) fn identifier(digest: Option<[u8; 32]>) -> Json {
    digest.map_or_else(
        || Json::array([Json::from(1_u64)]),
        |id| Json::array([Json::from(2_u64), Json::String(hex::encode(&id))]),
    )
}

fn selection(value: &Json) -> SummaryTest<'_> {
    assert_eq!(text(&value["access"]), "sparse");
    let test = array(&value["test"]);
    match (uint(&value["kind"]), test) {
        (1, [predicate, low, high]) => {
            let bound = |value: &Json| {
                assert_eq!(uint(&value[0]), 2);
                SummaryBound::Unsigned(uint(&value[1]))
            };
            SummaryTest::Range {
                predicate: text(predicate),
                low: bound(low),
                high: bound(high),
            }
        }
        (2, [tag, iri]) if uint(tag) == 1 => SummaryTest::Term(TermKey::Iri(text(iri))),
        _ => panic!("unsupported P5 selection {value:?}"),
    }
}

fn claim(value: SummaryClaim) -> Json {
    Json::from(match value {
        SummaryClaim::Verified => "verified",
        SummaryClaim::Unverified => "unverified",
        SummaryClaim::Contradicted => "contradicted",
    })
}

fn fold(value: FrameFold) -> Json {
    match value {
        FrameFold::NotContent => Json::from("not_content"),
        FrameFold::Opaque(OpaqueReason::Malformed) => {
            Json::array([Json::from("opaque"), Json::from("malformed")])
        }
        other => panic!("unexpected summary fold {other:?}"),
    }
}

fn finding(value: FrameRecordFinding) -> Json {
    let (name, reason) = match value {
        FrameRecordFinding::SummaryRange => ("index_claim_failed", "summary_range"),
        FrameRecordFinding::SummaryMembership => ("index_claim_failed", "summary_membership"),
        FrameRecordFinding::Malformed(MalformedReason::OutOfRange) => {
            ("malformed_value", "out_of_range")
        }
        other => panic!("unexpected summary finding {other:?}"),
    };
    Json::array([Json::from(name), Json::from(reason)])
}

fn report(
    claims: [Option<SummaryClaim>; 2],
    state: FrameFold,
    findings: &[FrameRecordFinding],
    rows: Vec<Json>,
) -> Json {
    let mut fields = Vec::new();
    if let [Some(range), Some(membership)] = claims
        && !claims.contains(&Some(SummaryClaim::Contradicted))
    {
        fields.extend([("range", claim(range)), ("membership", claim(membership))]);
    }
    if claims == [Some(SummaryClaim::Unverified); 2] {
        fields.push((
            "summary_findings",
            Json::array(findings.iter().copied().map(finding)),
        ));
    } else {
        fields.push(("fold", fold(state)));
        match findings {
            [] => (),
            [value] => fields.push(("finding", finding(*value))),
            _ => panic!("multiple summary findings {findings:?}"),
        }
        if state == FrameFold::NotContent {
            fields.push(("quad_ids", Json::array(rows)));
        }
    }
    Json::object(fields)
}

// P5 compares the segment's written IDs. Interning a literal may reserve
// an extra datatype handle in the graph's arena.
fn written_quads(bytes: &[u8], limits: ReadLimits) -> Vec<Json> {
    let opener = Item::first(bytes).unwrap().unwrap();
    let header = Header::decode(opener).unwrap();
    let mut verifier =
        SegmentVerifier::new(header.identifier().unwrap(), header.registry_version());
    let mut budget = PayloadBudget::new(limits.second_generation.payload);
    let mut rest = &bytes[opener.bytes().len()..];
    while let Some(item) = Item::first(rest).unwrap() {
        rest = &rest[item.bytes().len()..];
        let frame = item.frame().unwrap().unwrap();
        let checked = verifier.check(&frame, None, &mut budget).unwrap();
        if let Some(rows) = verifier.decode_rows(&checked) {
            return rows
                .unwrap()
                .rows
                .into_iter()
                .map(|row| {
                    let Row::Quad(ids, None) = row else {
                        panic!("default graph quad")
                    };
                    Json::array(ids.map(Json::from))
                })
                .collect();
        }
    }
    panic!("no checked row frame")
}

fn whole(bytes: &[u8], limits: ReadLimits, keys: &SignatureInputs<'_>, case: &Json) -> Json {
    let ReadGraph::Second(graph) =
        read_with_limits_and_signature_inputs(bytes, limits, keys).unwrap()
    else {
        panic!("generation 2 only")
    };
    graph.require_current_registry().unwrap();
    if let Some(probe) = case.get("selection") {
        let [summary] = graph.summaries() else {
            panic!("one summary")
        };
        let plan = summary.select(&selection(probe)).unwrap();
        return Json::object([(
            "plan",
            Json::array([
                Json::Bool(plan.exclude),
                Json::from(plan.first_frame),
                Json::from(plan.frame_count),
                Json::from(plan.kind),
                identifier(plan.summary_id),
                identifier(plan.signer),
            ]),
        )]);
    }
    let frame = graph
        .frame_wire
        .iter()
        .find(|frame| frame.position == 3)
        .unwrap();
    assert_eq!(frame.frame_type, Some(FrameType::Summary as u64));
    let claims = match graph.summaries() {
        [] => [None; 2],
        [summary] => [summary.range_claim(), summary.membership_claim()],
        _ => panic!("multiple summaries"),
    };
    let findings: Vec<_> = graph
        .frame_content_findings(frame.segment, frame.position)
        .unwrap()
        .collect();
    let rows =
        if frame.fold == FrameFold::NotContent && claims != [Some(SummaryClaim::Unverified); 2] {
            let rows = written_quads(bytes, limits);
            assert_eq!(graph.rdf.lines().count(), rows.len());
            rows
        } else {
            Vec::new()
        };
    report(claims, frame.fold, &findings, rows)
}

fn forward(bytes: &[u8], limits: ReadLimits, keys: SignatureInputs<'_>, width: usize) -> Json {
    let mut stream = Stream::core_with_work(limits.second_generation, limits.work, keys, None);
    let mut rows = Vec::new();
    let mut local = Vec::new();
    let mut summary = None;
    let mut openers = 0;
    for part in bytes.chunks(width) {
        stream
            .feed(part, |event| match event {
                Event::Opener(opener) => {
                    assert!(opener.state.current());
                    openers += 1;
                }
                Event::Arrival(_, Value::Term(id, Some(TermValue::Resolved(term)))) => {
                    local.push((term.handle, id));
                }
                Event::Arrival(_, Value::Row(RowValue::Typed(TypedRow::Quad(ids, None)))) => {
                    rows.push(Json::array(ids.map(|term| {
                        let TermValue::Resolved(term) = term else {
                            panic!("resolved term")
                        };
                        Json::from(
                            local
                                .iter()
                                .find(|(handle, _)| *handle == term.handle)
                                .unwrap()
                                .1,
                        )
                    })));
                }
                Event::Fold(frame) if frame.frame_type == Some(FrameType::Summary as u64) => {
                    assert_eq!(frame.position, 3);
                    assert!(summary.replace(frame).is_none());
                }
                _ => {}
            })
            .unwrap();
    }
    stream
        .result_delta(true, &mut super::ResultCursor::default(), |_| {})
        .unwrap();
    assert_eq!(openers, 1);
    let frame = summary.unwrap();
    let claims = frame.findings.summary_claims;
    let findings: Vec<_> = frame.index_read_findings().collect();
    report(claims, frame.state, &findings, rows)
}

pub(super) fn observe<'a>(
    access: &str,
    case: &Json,
    bytes: &[u8],
    limits: ReadLimits,
    keys: impl Fn() -> SignatureInputs<'a>,
) -> Json {
    match access {
        "whole" => whole(bytes, limits, &keys(), case),
        "forward" => {
            let narrow = forward(bytes, limits, keys(), 1);
            assert_eq!(narrow, forward(bytes, limits, keys(), bytes.len()));
            narrow
        }
        _ => panic!("unsupported access {access}"),
    }
}
