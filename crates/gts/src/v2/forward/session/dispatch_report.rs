// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::io::{self, Write};

use crate::model::Graph;
use crate::v2::read::file_findings::{
    FileReportFinding, write_legacy_result, write_unopened_result,
};
use crate::v2::read::report_header::{ReaderClaim, ReportHeader};
use crate::v2::{FileEnd, RESYNC_MAX_BYTES, ReadFailure, ReadLabellingLimits};

use super::{DispatchRejection, EndEvent, EndOutput, RecoveryFinding, Stream, Tail};
use crate::v2::forward::{ForwardSegmentReport, ResultCursor};
use crate::v2::read::report_file::write_forward_file_body;

impl<'keys> Stream<'keys> {
    /// Set the P7 hostile mark limits before the first byte. A restart keeps
    /// these limits. Forward reads apply only the scope's payload and formed
    /// limits. Return false and preserve the current limits after input.
    #[must_use]
    pub fn honour_marks(&mut self, limits: crate::v2::MarkLimits) -> bool {
        if self.point(false).position != self.origin || self.stop.is_some() || self.feed_failed {
            return false;
        }
        self.context.payload.marks = Some(limits);
        true
    }

    /// Start a generation 2 forward read without application profile checks.
    ///
    /// Stream-profile declarations produce an unchecked-profile finding.
    /// A generation 1 opener stops dispatch as unsupported. Restarts and
    /// temporary end projections keep this reader declaration.
    #[must_use]
    pub fn core_with_work(
        limits: crate::v2::ReadCapacity,
        work: crate::v2::ReadWork,
        signatures: crate::v2::SignatureInputs<'keys>,
        sealing: Option<&'keys crate::v2::sealing::SealingInputs>,
    ) -> Self {
        let mut stream = Self::with_work(limits, work, signatures, sealing);
        stream.readers = ReaderClaim::Core;
        stream
    }

    /// Start a forward read of either generation without checking application profiles.
    ///
    /// A generation 1 input delegates to the first-generation reader. A
    /// generation 2 input reports declared profiles as unchecked. This
    /// declaration also applies to restarts and temporary end projections.
    #[must_use]
    pub fn core_with_dispatch(
        limits: crate::v2::ReadCapacity,
        work: crate::v2::ReadWork,
        signatures: crate::v2::SignatureInputs<'keys>,
        sealing: Option<&'keys crate::v2::sealing::SealingInputs>,
    ) -> Self {
        let mut stream = Self::with_work(limits, work, signatures, sealing);
        stream.readers = ReaderClaim::CoreWithDispatch;
        stream
    }

    /// Write a populated forward read result from a caller's result point.
    ///
    /// Use the cursor after calling [`Self::result_delta`] on this stream,
    /// together with the segment records retained for that same point.
    /// The writer uses the captured point without scanning or replaying input.
    /// For a result with no segment, use [`Self::write_dispatch_read_result`].
    ///
    /// # Errors
    /// Returns an error if the cursor has no populated point, the segments
    /// disagree with the point, the report evidence is incomplete or the sink fails.
    pub fn write_segmented_read_result<W: Write + ?Sized>(
        &self,
        cursor: &ResultCursor,
        segments: &[ForwardSegmentReport<'_>],
        labelling: ReadLabellingLimits,
        sink: &mut W,
    ) -> io::Result<()> {
        self.context.work.admitted().map_err(io::Error::other)?;
        let point = cursor.observed_point().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "GTS result cursor has no observed point",
            )
        })?;
        if cursor.projected_frames().iter().any(|projected| {
            let supplied = usize::try_from(projected.segment)
                .ok()
                .and_then(|ordinal| segments.get(ordinal))
                .and_then(|segment| {
                    segment
                        .frames
                        .binary_search_by_key(&projected.position, |frame| frame.position)
                        .ok()
                        .map(|index| &segment.frames[index])
                });
            supplied != Some(projected)
        }) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "GTS supplied frame records disagree with the captured projection",
            ));
        }
        let header = ReportHeader {
            marks: self.context.payload.marks,
            readers: self.readers,
            read: self.limits,
            labelling,
            work: self.context.work.initial(),
            signatures: &self.context.signatures,
        };
        write_forward_file_body(
            sink,
            |sink| header.write_forward(sink),
            segments,
            (point.segment_count, point.segment_end),
            [point.damage_before_failure, point.tail],
            (point.visibility, point.file_end, point.left_out),
        )
    }

    /// Write the forward P7 read result before second-generation segments open.
    ///
    /// Returns `false` without writing when this point contains a segment,
    /// including a temporary recovery projection. Otherwise it writes the
    /// no-segment result or passes the first-generation graph to the supplied
    /// result encoder. Its optional tail is the original source read failure
    /// when present. The stream does not reinterpret the encoder's bytes.
    ///
    /// Supply the original input if the legacy dispatch did not retain all
    /// of it, as for [`Self::first_generation_graph_from`]. The labelling
    /// fields are the capacity claim. Forward access does not use them.
    /// A terminal generation refusal returned by [`Self::feed`] can still
    /// be written as a typed result here.
    ///
    /// # Errors
    /// Returns an input or projection failure outside the typed result,
    /// an error from the legacy result encoder, or an output error.
    pub fn write_dispatch_read_result<W: Write + ?Sized>(
        &self,
        end: bool,
        original: &[u8],
        labelling: ReadLabellingLimits,
        legacy: impl FnOnce(&Graph, Option<Tail>) -> io::Result<Vec<u8>>,
        sink: &mut W,
    ) -> io::Result<bool> {
        if self.feed_failed && !self.dispatch_stopped {
            return Err(io::Error::other(ReadFailure::ForwardStopped));
        }
        self.context.work.admitted().map_err(io::Error::other)?;
        if self.next_ordinal != 0 {
            return Ok(false);
        }
        let header = ReportHeader {
            marks: self.context.payload.marks,
            readers: self.readers,
            read: self.limits,
            labelling,
            work: self.context.work.initial(),
            signatures: &self.context.signatures,
        };
        if self.legacy.is_some()
            && let Some(graph) = self
                .first_generation_graph_from(end, original)
                .map_err(io::Error::other)?
        {
            let failed = self
                .stop
                .filter(|tail| matches!(tail, Tail::ReadFailed { .. }));
            let bytes = legacy(&graph, failed)?;
            write_legacy_result(sink, |sink| header.write_forward(sink), &bytes)?;
            return Ok(true);
        }

        let (initial, extra_damage, file_end, left_out, recovered_capacity) =
            if let Some(rejection) = self.dispatch_rejection {
                // No ordinary item after a rejected first item can open the file.
                // Only a resync accepted by the recovery scan can replace R1.
                let projected = if !self.dispatch_stopped {
                    self.project_recovery(
                        &mut self.context.payload.clone(),
                        &mut EndOutput::at_point(end, &mut |_| {}),
                    )
                    .map_err(io::Error::other)?
                } else {
                    None
                };
                let recovery = projected.and_then(|result| result.finding);
                if matches!(recovery, Some(RecoveryFinding::Recovered { .. })) {
                    return Ok(false);
                }
                // A placed candidate has its own nesting root. Its refusal
                // ends the read even when its enclosing item is foreign.
                let depth = projected
                    .and_then(|result| result.projection)
                    .and_then(|observation| observation.point.tail)
                    .or(self.stop)
                    .filter(|tail| matches!(tail, Tail::NestingDepth { .. }));
                let failed = self
                    .stop
                    .filter(|tail| matches!(tail, Tail::ReadFailed { .. }));
                (
                    Some(depth.map_or_else(|| rejection.finding(), FileReportFinding::from)),
                    failed.map(FileReportFinding::from),
                    super::file_end_at(depth.or(failed), FileEnd::NoCommit),
                    0,
                    recovery_capacity(recovery),
                )
            } else {
                let mut opened = false;
                let mut opener = |event| opened |= matches!(event, EndEvent::Opener(_));
                let mut output = EndOutput::at_point(end, &mut opener);
                let observation = self
                    .observe_point_with(&mut output)
                    .map_err(io::Error::other)?;
                if opened {
                    return Ok(false);
                }
                let point = observation.point;
                let initial = point.tail.map(FileReportFinding::from).or_else(|| {
                    (point.end && point.position == 0).then_some(FileReportFinding::Empty)
                });
                (
                    initial,
                    point.damage_before_failure.map(FileReportFinding::from),
                    point.file_end,
                    point.left_out,
                    recovery_capacity(observation.recovery),
                )
            };
        let recovery =
            self.initial_recovery_refusal
                .or(recovered_capacity)
                .map(|(offset, count)| FileReportFinding::RecoveryCapacity {
                    offset,
                    length: RESYNC_MAX_BYTES as u64,
                    count,
                });
        header.write_forward(sink)?;
        write_unopened_result(sink, [initial, extra_damage, recovery], file_end, left_out)?;
        Ok(true)
    }
}

const fn recovery_capacity(finding: Option<RecoveryFinding>) -> Option<(u64, u64)> {
    match finding {
        Some(RecoveryFinding::Capacity { offset, count }) => Some((offset, count)),
        _ => None,
    }
}

impl DispatchRejection {
    const fn finding(self) -> FileReportFinding {
        match self {
            Self::Foreign(length) => FileReportFinding::Foreign(length),
            Self::Unsupported(length) => FileReportFinding::Unsupported(length),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v2::{Generation, ReadCapacity};
    use purrdf_hash::hex;

    // The frame-independent envelope declares this reader's actual dual
    // generation, registry 3 and stream-profile capabilities, and the default
    // credits of the work budget, `2^40` each, that the stream began with.
    const HEADER: &str = concat!(
        "870203818203028b1a040000001a040000001b00000100000000001b0000010000000000",
        "1a040000001b00000010000000001a04000000",
        "1b00000020000000001b00000020000000001b0000002000000000028101828080",
    );
    const NO_ITEM: &str = "8702808081018201000400";

    fn result(stream: &Stream<'_>, end: bool) -> Vec<u8> {
        let mut report = Vec::new();
        assert!(
            stream
                .write_dispatch_read_result(
                    end,
                    &[],
                    ReadLabellingLimits::default(),
                    |_, _| panic!("the prefix has not dispatched a legacy result"),
                    &mut report,
                )
                .unwrap()
        );
        report
    }

    fn expected(body: &str) -> Vec<u8> {
        hex::decode(&[HEADER, body].concat()).unwrap()
    }

    #[test]
    fn failed_dispatch_keeps_an_already_undelimitable_prefix() {
        let mut stream = Stream::new(ReadCapacity::default());
        stream.feed(&[0xff, 0], |_| {}).unwrap();
        stream.read_failed(5);
        assert_eq!(
            result(&stream, false),
            expected(concat!(
                "8702808287088101810181018202008202028101",
                "870a810181018101820202820205810181018201000700",
            ))
        );
    }

    #[test]
    fn forward_dispatch_distinguishes_nonfinal_empty_torn_and_source_failure() {
        let first = [0x87, 1, 2, 3, 1, 0x81];
        let mut stream = Stream::new(ReadCapacity::default());
        assert_eq!(result(&stream, false), expected(NO_ITEM));
        assert_eq!(
            result(&stream, true),
            expected("87028081870181018101810181018101810181018201000400")
        );
        stream.feed(&first, |_| {}).unwrap();
        assert_eq!(result(&stream, false), expected(NO_ITEM));
        // File result from the pinned stream-before-first-item torn case.
        assert_eq!(
            result(&stream, true),
            expected("870280818709810181018101820200820206810181018201000501")
        );
        let mut failed = Stream::new(ReadCapacity::default());
        failed.feed(&first, |_| {}).unwrap();
        failed.read_failed(64);
        assert_eq!(
            result(&failed, false),
            expected("87028081870a81018101810182020682021840810181018201000700")
        );
        assert_eq!(result(&failed, false), result(&failed, true));

        stream.feed(&[1, 0x81, 1, 0x81, 1], |_| {}).unwrap();
        let mut report = Vec::new();
        assert!(
            !stream
                .write_dispatch_read_result(
                    true,
                    &[],
                    ReadLabellingLimits::default(),
                    |_, _| panic!("the prefix now opens a second-generation segment"),
                    &mut report,
                )
                .unwrap()
        );
        assert_eq!(report, [] as [u8; 0]);
    }

    #[test]
    fn a_conclusive_generation_refusal_keeps_the_original_first_item_extent() {
        for (input, generation, body) in [
            (
                [0x82, 1, 3, 0],
                Generation::Unsupported(3),
                "870280818703810181018101820200820203810181018201000400",
            ),
            (
                [0, 0xff, 0, 0],
                Generation::Unrecognized,
                "870280818702810181018101820200820201810181018201000400",
            ),
        ] {
            let mut stream = Stream::new(ReadCapacity {
                items: 1,
                ..ReadCapacity::default()
            });
            assert!(matches!(
                stream.feed(&input, |_| {}),
                Err(ReadFailure::Generation(actual)) if actual == generation
            ));
            let report = result(&stream, false);
            assert_eq!(
                &report[report.len() - body.len() / 2..],
                hex::decode(body).unwrap()
            );
            stream.read_failed(5);
            assert_eq!(result(&stream, false), report);
        }
        let mut stream = Stream::new(ReadCapacity::default());
        let mut foreign_then_header = vec![0];
        foreign_then_header.extend(
            crate::v2::SegmentWriter::new(Vec::new())
                .unwrap()
                .into_inner(),
        );
        stream.feed(&foreign_then_header, |_| {}).unwrap();
        for end in [false, true] {
            let mut cursor = ResultCursor::default();
            let delta = stream.result_delta(end, &mut cursor, |_| {}).unwrap();
            assert!(delta.openers().next().is_none());
            assert_eq!(cursor.observed_point().unwrap().segment_count, 0);
            assert_eq!(
                result(&stream, end),
                expected("870280818702810181018101820200820201810181018201000400")
            );
        }
    }

    #[test]
    fn foreign_dispatch_keeps_the_actual_failed_request() {
        let mut stream = Stream::new(ReadCapacity::default());
        stream.feed(&[0], |_| {}).unwrap();
        assert_eq!(
            result(&stream, false),
            expected("870280818702810181018101820200820201810181018201000400")
        );
        stream.read_failed(5);
        for end in [false, true] {
            assert_eq!(
                result(&stream, end),
                expected(concat!(
                    "8702808287028101810181018202008202018101",
                    "870a810181018101820201820205810181018201000700",
                ))
            );
        }
    }

    #[test]
    fn core_reader_keeps_its_generation_and_profile_declaration_after_restart() {
        use crate::v2::forward::Event;
        use crate::v2::{
            ReadGraph, ReadLimits, ReadWork, SegmentWriter, SignatureInputs, WholeFileRead,
            read_core_with_file_outcome,
        };

        let mut stream = Stream::core_with_work(
            ReadCapacity::default(),
            ReadWork::default(),
            SignatureInputs::default(),
            None,
        );
        let legacy = crate::writer::Writer::new("generic").into_bytes();
        assert!(matches!(
            stream.feed(&legacy, |_| panic!("legacy input delivered a v2 event")),
            Err(ReadFailure::Generation(Generation::Unsupported(1)))
        ));
        let dispatch = result(&stream, true);
        assert_eq!(&dispatch[..4], &[0x87, 1, 3, 0x80]);

        stream.restart_at(0);
        let bytes = SegmentWriter::new_live(Vec::new()).unwrap().into_inner();
        let mut opened = None;
        stream
            .feed(&bytes, |event| {
                if let Event::Opener(opener) = event {
                    opened = Some(opener);
                }
            })
            .unwrap();
        let opener = opened.expect("live opener");
        assert_eq!(opener.profile_capability(), None);
        assert_eq!(opener.unchecked_profile().unwrap().get(), 3);

        let signatures = SignatureInputs::default();
        let WholeFileRead::Opened(file) =
            read_core_with_file_outcome(&bytes, ReadLimits::default(), &signatures, None).unwrap()
        else {
            panic!("whole reader refused the live opener");
        };
        let ReadGraph::Second(graph) = file.graph else {
            panic!("live opener dispatched to the legacy reader");
        };
        assert_eq!(graph.profile_capabilities, []);
        assert_eq!(graph.profile_violations, []);
        assert_eq!(graph.unchecked_profiles.len(), 1);
        assert_eq!(
            Some(graph.unchecked_profiles[0].profile),
            opener.unchecked_profile()
        );
    }

    #[test]
    fn forward_legacy_dispatch_waits_for_end_and_preserves_the_encoded_result() {
        let mut writer = crate::writer::Writer::new("generic");
        writer.add_blob(b"legacy content", Some("text/plain"), None);
        let input = writer.into_bytes();
        let mut stream = Stream::new(ReadCapacity::default());
        stream
            .feed(&input, |event| {
                panic!("legacy input gives no V2 event: {event:?}")
            })
            .unwrap();
        assert_eq!(result(&stream, false), expected(NO_ITEM));
        for failed in [false, true] {
            if failed {
                stream.read_failed(7);
            }
            let mut report = Vec::new();
            assert!(
                stream
                    .write_dispatch_read_result(
                        !failed,
                        &input,
                        ReadLabellingLimits::default(),
                        |graph, failure| {
                            assert_eq!(graph.segment_heads.len(), 1);
                            assert_eq!(
                                failure,
                                failed.then_some(Tail::ReadFailed {
                                    offset: input.len() as u64,
                                    length: 7
                                })
                            );
                            Ok(vec![0, 0xff])
                        },
                        &mut report,
                    )
                    .unwrap()
            );
            assert_eq!(report, expected("82014200ff"));
        }
    }
}
