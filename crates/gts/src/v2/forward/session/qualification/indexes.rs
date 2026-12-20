// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P5 frame findings from the requested access, independent of selection.

use super::{Event, Json, Stream};
use crate::v2::forward::{ContentFinding, FrameFold, PayloadVerdict};
use crate::v2::{
    FrameRecordFinding, FrameType, PayloadRefusal, ReadGraph, ReadLimits, SignatureInputs,
    SignatureStatus, read_with_limits_and_signature_inputs,
};

#[derive(Default)]
pub(super) struct Indexes {
    pub items: Vec<u64>,
    pub problems: Vec<(u64, FrameRecordFinding)>,
    pub signed: Vec<u64>,
    pub metadata: Vec<u64>,
}

fn labels(finding: FrameRecordFinding) -> [&'static str; 2] {
    match finding {
        FrameRecordFinding::Malformed(reason) => ["malformed_value", reason.code()],
        FrameRecordFinding::StringIndex => ["index_claim_failed", "string_index"],
        FrameRecordFinding::SourceIndex => ["index_claim_failed", "source_index"],
        FrameRecordFinding::PayloadUnchecked(PayloadRefusal::DecodedSize(_)) => {
            ["exceeds_capacity", "decoded_size"]
        }
        other => panic!("unexpected finding {other:?}"),
    }
}

impl Indexes {
    pub(super) fn read(
        bytes: &[u8],
        limits: ReadLimits,
        keys: SignatureInputs<'_>,
        kind: FrameType,
        access: &str,
    ) -> Self {
        let mut observed = Self::default();
        match access {
            "whole" => {
                let ReadGraph::Second(graph) =
                    read_with_limits_and_signature_inputs(bytes, limits, &keys).unwrap()
                else {
                    panic!("generation 2")
                };
                graph.require_current_registry().unwrap();
                for wire in &graph.frame_wire {
                    if wire.frame_type != Some(kind as u64) {
                        continue;
                    }
                    let position = wire.position as u64;
                    observed.items.push(position);
                    if wire.fold == FrameFold::NotContent {
                        observed.metadata.push(position);
                    }
                    if graph.signatures.iter().any(|record| {
                        record.segment == wire.segment
                            && record.position == wire.position
                            && record
                                .checks
                                .iter()
                                .any(|check| check.status == SignatureStatus::Valid)
                    }) {
                        observed.signed.push(position);
                    }
                    let problems = graph
                        .frame_envelope_findings(wire.segment, wire.position)
                        .unwrap()
                        .chain(
                            graph
                                .frame_content_findings(wire.segment, wire.position)
                                .unwrap(),
                        );
                    observed
                        .problems
                        .extend(problems.map(|finding| (position, finding)));
                }
            }
            "forward" => {
                let mut stream =
                    Stream::core_with_work(limits.second_generation, limits.work, keys, None);
                let mut openers = 0;
                for part in bytes.chunks(1) {
                    stream
                        .feed(part, |event| match event {
                            Event::Opener(opener) => {
                                assert!(opener.state.current());
                                openers += 1;
                            }
                            Event::Fold(frame) if frame.frame_type == Some(kind as u64) => {
                                let position = frame.position;
                                observed.items.push(position);
                                if frame.state == FrameFold::NotContent {
                                    observed.metadata.push(position);
                                }
                                if frame
                                    .signatures
                                    .iter()
                                    .any(|check| check.status == SignatureStatus::Valid)
                                {
                                    observed.signed.push(position);
                                }
                                if let Some(error) = frame.findings.wire {
                                    observed.problems.push((
                                        position,
                                        FrameRecordFinding::Malformed(error.reason),
                                    ));
                                }
                                if let Some(ContentFinding::Malformed(error)) =
                                    frame.findings.content
                                {
                                    observed.problems.push((
                                        position,
                                        FrameRecordFinding::Malformed(error.reason),
                                    ));
                                }
                                if let PayloadVerdict::Unchecked(reason) = frame.checks.payload {
                                    observed.problems.push((
                                        position,
                                        FrameRecordFinding::PayloadUnchecked(reason),
                                    ));
                                }
                                observed.problems.extend(
                                    frame
                                        .index_read_findings()
                                        .map(|finding| (position, finding)),
                                );
                            }
                            _ => {}
                        })
                        .unwrap();
                }
                stream
                    .result_delta(true, &mut super::ResultCursor::default(), |_| {})
                    .unwrap();
                assert!(openers > 0);
            }
            _ => panic!("unsupported index access {access}"),
        }
        assert!(!observed.items.is_empty(), "no {kind:?} frames");
        observed
    }

    pub(super) fn item(&self) -> u64 {
        let [item] = self.items.as_slice() else {
            panic!("expected one index")
        };
        *item
    }

    pub(super) fn finding(&self) -> Json {
        let [(_, value)] = self.problems.as_slice() else {
            panic!("one finding: {:?}", self.problems)
        };
        Json::array(labels(*value).map(Json::from))
    }

    pub(super) fn findings(&self) -> Json {
        Json::array(self.problems.iter().map(|(position, value)| {
            let [name, reason] = labels(*value);
            Json::array([Json::from(*position), Json::from(name), Json::from(reason)])
        }))
    }
}
