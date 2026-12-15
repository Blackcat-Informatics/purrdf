// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! A forward stream reports segment boundaries exactly, whatever the chunking.

use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};
use purrdf_gts::v2::forward::{PointChange, ResultCursor, Stream};
use purrdf_gts::v2::{ReadCapacity, SegmentWriter};
use std::num::NonZeroUsize;

fn segment(payload: &[u8], commit: bool) -> Vec<u8> {
    let mut writer = SegmentWriter::new(Vec::new()).expect("a segment opens");
    writer.add_blob(payload, None).expect("the blob appends");
    if commit {
        writer.add_commit().expect("the commit appends");
    }
    writer.into_inner()
}

/// After every feed, `sealed_end` is `Some(end)` exactly when the bytes fed
/// are whole committed segments, for every chunk size from one byte to the
/// whole input. Cuts inside a frame, after a frame before its commit and
/// inside the following opener all answer `None`.
#[test]
fn sealed_end_is_exact_at_every_chunk_size() {
    let first = segment(b"first segment payload", true);
    let second = segment(b"second", true);
    let ends = [first.len() as u64, (first.len() + second.len()) as u64];
    let mut input = first;
    input.extend_from_slice(&second);
    for size in 1..=input.len() {
        let mut stream = Stream::new(ReadCapacity::default());
        assert_eq!(stream.sealed_end(), None, "nothing fed");
        let mut fed = 0_u64;
        for chunk in input.chunks(size) {
            stream.feed(chunk, |_| {}).expect("the chunk feeds");
            fed += chunk.len() as u64;
            let expected = ends.contains(&fed).then_some(fed);
            assert_eq!(stream.sealed_end(), expected, "chunk {size}, fed {fed}");
        }
    }
}

/// A segment whose last frame is not a commit is never sealed, however it is
/// fed, and a later feed still proceeds after the query.
#[test]
fn an_uncommitted_frame_is_not_a_sealed_end() {
    let open = segment(b"no commit", false);
    let mut stream = Stream::new(ReadCapacity::default());
    stream.feed(&open, |_| {}).expect("the segment feeds");
    assert_eq!(stream.sealed_end(), None);
    let closed = segment(b"no commit", true);
    let mut stream = Stream::new(ReadCapacity::default());
    stream.feed(&closed, |_| {}).expect("the segment feeds");
    assert_eq!(stream.sealed_end(), Some(closed.len() as u64));
}

/// A closable segment is sealed at its last commit and again at its locator,
/// never while its closing index, parity frame or offsets item stand after
/// the commit: a reader that restarted there would meet the rest of the same
/// segment, not an opener.
#[test]
fn closing_material_is_not_a_sealed_end_until_its_locator() {
    let mut writer = SegmentWriter::new_indexed(Vec::new()).expect("a segment opens");
    writer
        .add_blob(b"closable payload", None)
        .expect("the blob appends");
    writer.add_commit().expect("the commit appends");
    writer
        .close_indexed(
            Limit::new(0),
            &mut LabellingCapacity::new(u64::MAX, u64::MAX),
        )
        .expect("the segment closes");
    let input = writer.into_inner();
    let mut stream = Stream::new(ReadCapacity::default());
    let mut sealed = Vec::new();
    for (at, byte) in input.iter().enumerate() {
        stream
            .feed(std::slice::from_ref(byte), |_| {})
            .expect("the byte feeds");
        if let Some(end) = stream.sealed_end() {
            assert_eq!(end, at as u64 + 1, "a seal stands at the bytes fed");
            sealed.push(end);
        }
    }
    let [commit, locator] = sealed[..] else {
        panic!("sealed at the commit and the locator only, got {sealed:?}");
    };
    assert!(commit < locator, "the closing material follows the commit");
    assert_eq!(locator, input.len() as u64);
}

/// A segment left without its commit is never sealed, so no later segment
/// that does commit makes the prefix sealed; the same two segments, each
/// committed, are sealed at the end of the second.
#[test]
fn an_earlier_uncommitted_segment_keeps_a_later_commit_from_sealing() {
    let committed = segment(b"committed", true);
    let later = segment(b"later", true);
    let mut sealed = committed;
    sealed.extend_from_slice(&later);
    let mut stream = Stream::new(ReadCapacity::default());
    stream.feed(&sealed, |_| {}).expect("the segments feed");
    assert_eq!(stream.sealed_end(), Some(sealed.len() as u64));

    let mut unsealed = segment(b"uncommitted", false);
    unsealed.extend_from_slice(&later);
    let mut stream = Stream::new(ReadCapacity::default());
    stream.feed(&unsealed, |_| {}).expect("the segments feed");
    assert_eq!(stream.sealed_end(), None);
}

/// Damage before the first readable segment leaves the prefix unsealed: a
/// committed segment recovered after it does not make `sealed_end` answer,
/// while the same segment with nothing before it does.
#[test]
fn initial_damage_keeps_a_recovered_commit_from_sealing() {
    let junk = [0xff_u8; 9];
    let mut writer = SegmentWriter::append_resync(
        junk.to_vec(),
        junk.len() as u64,
        NonZeroUsize::MIN,
        |sink: &mut Vec<u8>, bytes: &[u8]| {
            sink.extend_from_slice(bytes);
            Ok(sink.len() as u64)
        },
    )
    .expect("the resync opener appends");
    writer
        .add_blob(b"recovered", None)
        .expect("the blob appends");
    writer.add_commit().expect("the commit appends");
    let damaged = writer.into_inner();
    let mut stream = Stream::new(ReadCapacity::default());
    stream.feed(&damaged, |_| {}).expect("the bytes feed");
    assert_eq!(stream.sealed_end(), None);

    let clean = segment(b"recovered", true);
    let mut stream = Stream::new(ReadCapacity::default());
    stream.feed(&clean, |_| {}).expect("the segment feeds");
    assert_eq!(stream.sealed_end(), Some(clean.len() as u64));
}

/// A closable segment is closed only by a locator whose distance names its
/// index frame: the same file with a damaged locator is not sealed at its end.
#[test]
fn a_locator_that_fails_its_check_does_not_close_the_segment() {
    let mut writer = SegmentWriter::new_indexed(Vec::new()).expect("a segment opens");
    writer
        .add_blob(b"closable payload", None)
        .expect("the blob appends");
    writer.add_commit().expect("the commit appends");
    writer
        .close_indexed(
            Limit::new(0),
            &mut LabellingCapacity::new(u64::MAX, u64::MAX),
        )
        .expect("the segment closes");
    let input = writer.into_inner();
    let mut stream = Stream::new(ReadCapacity::default());
    stream.feed(&input, |_| {}).expect("the segment feeds");
    assert_eq!(stream.sealed_end(), Some(input.len() as u64));

    let mut damaged = input;
    let last = damaged.len() - 1;
    damaged[last] ^= 0x01;
    let mut stream = Stream::new(ReadCapacity::default());
    stream.feed(&damaged, |_| {}).expect("the segment feeds");
    assert_eq!(stream.sealed_end(), None);
}

/// A stream is held by value and moved. Its inline size is bounded, so growth
/// is a deliberate change: the per-frame capture, the open segment and the
/// recovery run live behind boxes.
#[test]
fn a_stream_stays_within_its_documented_size() {
    assert!(
        size_of::<Stream<'static>>() <= 16 * 1024,
        "a Stream is {} bytes inline, above the documented 16 KiB",
        size_of::<Stream<'static>>()
    );
}

/// The events as text, with the lineage finding removed: it relates a segment
/// to the segments this stream read earlier, so a stream started at a
/// boundary cannot report what a pass from the start reports.
fn events(stream: &mut Stream<'_>, bytes: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    stream
        .feed(bytes, |event| {
            let text = format!("{event:?}");
            out.push(match text.split_once("lineage_findings: [") {
                Some((head, tail)) => {
                    let rest = tail.split_once("], ").map_or("", |(_, rest)| rest);
                    format!("{head}{rest}")
                }
                None => text,
            });
        })
        .expect("the bytes feed");
    out
}

/// Reading a file in one pass and reading each segment from its boundary
/// through `starting_at` report the same events with the same absolute
/// offsets; only the segment ordinal, which counts from the stream's first
/// segment, differs. `restart_at` over a stream that has read the first
/// segment gives the same events as a fresh `starting_at` stream.
#[test]
fn a_stream_started_at_a_boundary_reports_absolute_offsets() {
    let first = segment(b"first segment payload", true);
    let second = segment(b"second", true);
    let boundary = first.len() as u64;
    let mut input = first.clone();
    input.extend_from_slice(&second);

    let mut whole = Stream::new(ReadCapacity::default());
    let together = events(&mut whole, &input);
    let split = together
        .iter()
        .position(|event| {
            event.starts_with("Opener(") && event.contains(&format!("offset: {boundary},"))
        })
        .expect("the second opener is reported");
    let second_in_pass: Vec<String> = together[split..]
        .iter()
        .map(|event| event.replace("segment: 1,", "segment: 0,"))
        .collect();

    let mut fresh = Stream::starting_at(ReadCapacity::default(), boundary);
    assert_eq!(events(&mut fresh, &second), second_in_pass);

    let mut reused = Stream::new(ReadCapacity::default());
    events(&mut reused, &first);
    assert_eq!(reused.sealed_end(), Some(boundary));
    reused.restart_at(boundary);
    assert_eq!(events(&mut reused, &second), second_in_pass);
    assert_eq!(reused.sealed_end(), Some(input.len() as u64));
}

/// A start that is not an opener is a finding, not a panic, and is the same
/// finding at any origin: the stream never reads as ending at a valid commit.
#[test]
fn a_start_that_is_not_an_opener_fails_as_at_offset_zero() {
    let junk = b"\x41not an opener";
    let outcome = |origin: u64| {
        let mut stream = Stream::starting_at(ReadCapacity::default(), origin);
        let fed = stream
            .feed(junk, |_| {})
            .map_err(|error| format!("{error:?}"));
        let ends: Vec<String> = stream
            .result_delta(true, &mut ResultCursor::default(), |_| {})
            .expect("the observation is made")
            .iter()
            .filter(|change| matches!(change, PointChange::FileEnd(_)))
            .map(|change| format!("{change:?}"))
            .collect();
        (fed, ends, stream.sealed_end())
    };
    let at_zero = outcome(0);
    assert_eq!(at_zero.2, None);
    assert!(
        !at_zero.1.iter().any(|end| end.contains("AtValidCommit")),
        "{at_zero:?}"
    );
    assert_eq!(outcome(1000), at_zero);
}
