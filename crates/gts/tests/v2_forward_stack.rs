// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Forward recovery of failed items runs on a small thread stack and reads
//! the same on a large one.

use std::fmt::Write as _;

use std::num::NonZeroUsize;

use purrdf_gts::v2::forward::{ResultCursor, Stream};
use purrdf_gts::v2::{FrameCompression, ReadCapacity, SegmentWriter};
use purrdf_hash::blake3::Hasher;

/// Recovery is iterative, so its stack use is one fixed call chain. The
/// deepest one, a decided loss checking a link, holds about 110 KiB of frames
/// in an optimized build, most of it the frame hasher's 16 KiB buffer and its
/// callers' locals.
const SMALL_STACK: usize = 256 * 1024;
const LARGE_STACK: usize = 16 * 1024 * 1024;
/// Eight times the 4 KiB lookahead that each failed item's resync decision
/// needs, so that the runs of failed one-byte items span many held buffers.
/// The work such a run costs is bounded by a counted operation, in the
/// `adjacent_failed_items_cost_their_bytes_and_one_lookahead` test of the
/// session; this size serves the stack comparison.
const REPEATED: usize = 32 * 1024;
/// Noise reaches the deepest call chain, a decided loss that checks a link.
const NOISE: usize = 192 * 1024;

fn segment(commit: bool) -> Vec<u8> {
    let mut writer = SegmentWriter::new(Vec::new()).expect("a segment opens");
    writer.add_blob(b"payload", None).expect("the blob appends");
    if commit {
        writer.add_commit().expect("the commit appends");
    }
    writer.into_inner()
}

/// Deterministic noise, so the families are reproducible.
fn noise(length: usize) -> Vec<u8> {
    purrdf_testkit::rng::splitmix64_bytes(length, 0x1941_c0de_5eed_0001)
}

/// A file of one segment followed by `count` resync segments that the
/// append writer adds, with the byte range each append wrote.
fn resync_appends(count: usize) -> (Vec<u8>, Vec<std::ops::Range<usize>>) {
    let mut file = segment(true);
    let mut ranges = Vec::new();
    for _ in 0..count {
        let start = file.len();
        let mut writer = SegmentWriter::append_resync(
            file,
            start as u64,
            NonZeroUsize::MIN,
            |sink: &mut Vec<u8>, bytes: &[u8]| {
                sink.extend_from_slice(bytes);
                Ok(sink.len() as u64)
            },
        )
        .expect("the append opens");
        writer
            .add_blob(b"appended", None)
            .expect("the blob appends");
        writer.add_commit().expect("the commit appends");
        file = writer.into_inner();
        ranges.push(start..file.len());
    }
    (file, ranges)
}

fn compressed_segment() -> Vec<u8> {
    let mut writer = SegmentWriter::new(Vec::new())
        .expect("a segment opens")
        .compressed(FrameCompression::level(3).expect("a valid level"));
    writer
        .add_blob(&b"event capture ".repeat(64), None)
        .expect("the blob appends");
    writer.add_commit().expect("the commit appends");
    writer.into_inner()
}

fn families() -> Vec<(String, Vec<u8>)> {
    let whole = segment(true);
    let opener = whole[..11].to_vec();
    let frame = whole[11..].to_vec();
    let mut out = Vec::new();
    for byte in [
        0x00_u8, 0x01, 0x40, 0x60, 0x80, 0x81, 0x9f, 0xa0, 0xc0, 0xf6, 0xff,
    ] {
        let mut input = opener.clone();
        input.extend(std::iter::repeat_n(byte, REPEATED));
        out.push((format!("opener then {byte:#04x}"), input));
    }
    let mut zeros = whole.clone();
    zeros.extend(std::iter::repeat_n(0_u8, REPEATED));
    out.push(("segment then zeros".into(), zeros));
    let mut broken = opener.clone();
    for _ in 0..512 {
        let mut damaged = frame.clone();
        damaged[8] ^= 0xff;
        broken.extend(damaged);
    }
    out.push(("repeated frames with a broken link".into(), broken));
    let mut openers = Vec::new();
    for _ in 0..4096 {
        openers.extend_from_slice(&opener);
    }
    out.push(("repeated openers".into(), openers));
    let mut torn = Vec::new();
    for _ in 0..2048 {
        torn.extend_from_slice(&whole[..whole.len() / 2]);
        torn.extend(noise(7));
    }
    out.push(("torn segments between noise".into(), torn));
    out.push(("random bytes".into(), noise(NOISE)));
    let (resynced, ranges) = resync_appends(64);
    let first = ranges[0].start;
    out.push(("repeated resync openers".into(), resynced.clone()));
    let mut truncated = resynced[..first].to_vec();
    let mut garbled = truncated.clone();
    for (index, range) in ranges.iter().enumerate() {
        let part = &resynced[range.clone()];
        truncated.extend_from_slice(&part[..part.len() / 2]);
        garbled.extend_from_slice(part);
        garbled.extend(noise(7 + index % 5));
    }
    out.push(("truncated resync openers".into(), truncated));
    out.push(("resync openers with garbage between".into(), garbled));
    out.push((
        "repeated compressed segments".into(),
        compressed_segment().repeat(64),
    ));
    out
}

/// What a read of `input` reports, in 4 KiB pieces: a digest of every event
/// the feeds emit and every result change at the end, then the feed error or
/// the result error, if any. A small-stack run that dropped or reordered a
/// recovery decision changes the digest.
fn read(input: &[u8], capacity: ReadCapacity) -> String {
    let mut stream = Stream::new(capacity);
    let mut digest = Hasher::new();
    let mut line = String::new();
    let mut report = String::new();
    for chunk in input.chunks(4096) {
        let fed = stream.feed(chunk, |event| {
            line.clear();
            write!(line, "{event:?}").expect("a String accepts every write");
            digest.update(line.as_bytes());
        });
        if let Err(error) = fed {
            write!(report, "feed {error:?};").expect("a String accepts every write");
            break;
        }
    }
    let mut fold_digest = |line: &mut String, change: &dyn std::fmt::Debug| {
        line.clear();
        write!(line, "{change:?}").expect("a String accepts every write");
        digest.update(line.as_bytes());
    };
    match stream.result_delta(true, &mut ResultCursor::default(), |fold| {
        fold_digest(&mut line, &fold);
    }) {
        Ok(changes) => {
            for change in changes.iter() {
                fold_digest(&mut line, &change);
            }
            for change in changes.openers() {
                fold_digest(&mut line, &change);
            }
            for change in changes.segments() {
                fold_digest(&mut line, &change);
            }
            for change in changes.items() {
                fold_digest(&mut line, &change);
            }
        }
        Err(error) => write!(report, "result {error:?};").expect("a String accepts every write"),
    }
    write!(
        report,
        "{}",
        purrdf_hash::hex::encode(digest.finalize().as_bytes())
    )
    .expect("a String accepts every write");
    report
}

fn on_stack(size: usize, input: Vec<u8>, capacity: ReadCapacity) -> String {
    std::thread::Builder::new()
        .stack_size(size)
        .spawn(move || read(&input, capacity))
        .expect("the thread starts")
        .join()
        .expect("the read does not overflow its stack")
}

/// Recovery does not nest, so a 256 KiB stack reads every family of hostile
/// input exactly as a 16 MiB stack does, with the default item limit and with
/// a limit that is reached inside a retained window.
#[test]
fn recovery_reads_the_same_on_a_small_stack() {
    let tight = ReadCapacity {
        items: 64,
        ..ReadCapacity::default()
    };
    for (name, input) in families() {
        for capacity in [ReadCapacity::default(), tight] {
            let small = on_stack(SMALL_STACK, input.clone(), capacity);
            let large = on_stack(LARGE_STACK, input.clone(), capacity);
            assert_eq!(small, large, "{name}");
        }
    }
}
