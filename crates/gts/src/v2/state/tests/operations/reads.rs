// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P12 page observations at the whole, fragmented and sparse interfaces.
use super::super::{Array, Bank, Bytes, Value, encode, meter, n};
use crate::v2::{
    self, FrameType, ReadCapacity, ReadGraph,
    forward::{Event, FrameFold, ResultCursor, Stream},
    state::slot::Extents,
};
use purrdf_lex::{cbor, json::Value as Json};

pub(super) fn read(label: &str, input: &mut [u8], base: &Extents, unit: &[u8; 32]) -> Json {
    if label == "forward-page" {
        let mut stream = Stream::new(ReadCapacity::default());
        let mut pages = 0_u64;
        let mut commits = 0_u64;
        for chunk in input.chunks(17) {
            stream
                .feed(chunk, |e| {
                    if let Event::Identifier(arrival, _) = e
                        && arrival.segment == 1
                    {
                        if arrival.position == 7 {
                            commits += 1;
                        } else {
                            pages += 1;
                        }
                    }
                })
                .unwrap();
        }
        stream
            .result_delta(true, &mut ResultCursor::default(), |_| {})
            .unwrap();
        return Json::object([
            ("page_arrivals", Json::from(pages)),
            ("commit_arrivals", Json::from(commits)),
        ]);
    }
    if label == "range-page" {
        let end = input.len() as u64;
        let result = v2::read_range(
            end,
            v2::RangeQuery {
                segment_end: end,
                target: v2::RangeTarget::Unit(unit),
                suppression: false,
            },
            ReadCapacity::default(),
            |offset, bytes| {
                let start = usize::try_from(offset).unwrap();
                bytes.copy_from_slice(&input[start..start + bytes.len()]);
                Ok::<_, std::io::Error>(())
            },
        )
        .unwrap();
        let Err(v2::RangeReason::Locator) = result.outcome else {
            panic!("unexpected range result")
        };
        return Json::object([
            ("range_status", Json::from("unknown")),
            ("reason", Json::from("locator")),
        ]);
    }
    let slot = base.get(Bank::Zero, 0).unwrap();
    if label != "whole-page" {
        let frame = &mut input[slot.start..slot.end];
        let mut value = cbor::decode(frame, cbor::Limits::DEFAULT).unwrap();
        let Array(fields) = &mut value else {
            panic!("frame")
        };
        match label {
            "page-flags" => fields[3] = Value::Bool(false),
            "slot-length" | "page-revision" => {
                let Array(content) = &mut fields[4] else {
                    panic!("page content")
                };
                if label == "slot-length" {
                    content[5] = n(73);
                } else {
                    content[0] = n(3);
                }
            }
            _ => panic!("unrecognized page operation {label}"),
        }
        frame.copy_from_slice(&encode(&Array(fields.clone())));
        let Bytes(payload) = &fields[8] else {
            panic!("stored page")
        };
        let parts = slot
            .prepare(input, payload, &base.opener, &mut meter())
            .unwrap();
        input[slot.identifier..slot.identifier + 32].copy_from_slice(&parts.identifier);
    }
    let ReadGraph::Second(graph) = v2::read(input, ReadCapacity::default()).unwrap() else {
        panic!("generation 2")
    };
    graph.require_current_registry().unwrap();
    if label == "whole-page" {
        let pages: Vec<_> = graph
            .frame_wire
            .iter()
            .filter(|frame| {
                frame.segment == 1 && frame.frame_type == Some(FrameType::StatePage as u64)
            })
            .collect();
        assert_eq!(pages.len(), 6);
        assert!(pages.iter().all(|f| f.fold == FrameFold::NotContent));
        let committed = graph
            .segment_durability
            .iter()
            .find(|d| d.segment == 1)
            .unwrap()
            .committed_frames;
        let authenticated = graph
            .segment_authentication
            .iter()
            .find(|d| d.segment == 1)
            .unwrap()
            .authenticated_frames;
        assert_eq!(authenticated, 0);
        return Json::object([
            ("page", Json::from("not_content")),
            ("committed_frames", Json::from(committed)),
            ("authenticated_pages", Json::from(authenticated)),
        ]);
    }
    let error = graph
        .frame_wire_findings
        .iter()
        .find(|f| f.segment == 1 && f.position == 1)
        .and_then(|f| f.malformed)
        .or_else(|| {
            let failure = graph
                .frame_failures
                .iter()
                .find(|f| f.offset == slot.start)?;
            if let v2::ReadFailure::Wire(wire) = &failure.failure {
                Some(*wire)
            } else {
                None
            }
        })
        .unwrap();
    let reason = match error.reason {
        v2::MalformedReason::OutOfRange => "out_of_range",
        v2::MalformedReason::InconsistentCounts => "inconsistent_counts",
        v2::MalformedReason::ForbiddenCombination => "forbidden_combination",
        reason => panic!("unsupported malformed reason {reason:?}"),
    };
    Json::object([
        ("finding", Json::from("malformed_value")),
        ("reason", Json::from(reason)),
    ])
}
