// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use super::{AppendReadTail, ReadGraph, ReadLimits, SignatureInputs, WholeFileRead};
use crate::v2::{SegmentWriter, read_second_only_with_file_outcome};

fn tail(bytes: &[u8], limits: ReadLimits) -> AppendReadTail {
    let keys = SignatureInputs::default();
    let WholeFileRead::Opened(file) =
        read_second_only_with_file_outcome(bytes, limits, &keys, None).unwrap()
    else {
        panic!("expected an opened file");
    };
    let ReadGraph::Second(graph) = file.graph else {
        panic!("expected a generation 2 result");
    };
    graph.append_tail
}

#[test]
fn append_lineage_uses_the_terminal_reader_head_not_the_last_readable_opener() {
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    let ordinal = None;
    let opener = *writer.head().unwrap();
    writer.add_blob(b"contents", None).unwrap();
    let frame = *writer.head().unwrap();
    assert_ne!(frame, opener);
    let mut bytes = writer.into_inner();
    let complete = tail(&bytes, ReadLimits::default());
    assert!(complete.complete);
    assert_eq!(complete.last_segment, Some((frame, ordinal)));

    // An ordinary opener with an invalid hash algorithm is a final
    // unreadable segment. It must not inherit the previous segment's head.
    let mut next = SegmentWriter::new(Vec::new()).unwrap().into_inner();
    next[4] = 0;
    bytes.extend(next);
    assert!(tail(&bytes, ReadLimits::default()).last_segment.is_none());
}

#[test]
fn append_filler_admission_uses_read_totals_not_per_frame_limits() {
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_blob(b"contents", None).unwrap();
    let bytes = writer.into_inner();
    let mut limits = ReadLimits::default();
    limits.second_generation.payload.decoded_bytes_per_read = 0;
    assert!(!tail(&bytes, limits).complete);

    limits = ReadLimits::default();
    limits.second_generation.payload.stored_bytes_per_frame = 0;
    assert!(tail(&bytes, limits).complete);

    limits = ReadLimits::default();
    limits.second_generation.items = 2;
    assert!(!tail(&bytes, limits).complete);
    limits.second_generation.items = 3;
    assert!(tail(&bytes, limits).complete);
}
