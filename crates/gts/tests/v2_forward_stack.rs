// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Forward recovery of failed items runs on a small thread stack and reads
//! the same on a large one.

use std::fmt::Write as _;

use purrdf_gts::v2::forward::{PointChange, ResultCursor, Stream};
use purrdf_gts::v2::{ReadCapacity, SegmentWriter};

/// Recovery is iterative, so its stack use is one fixed call chain. The
/// deepest one, a decided loss checking a link, holds about 110 KiB of frames
/// in an optimized build, most of it the frame hasher's 16 KiB buffer and its
/// callers' locals.
const SMALL_STACK: usize = 256 * 1024;
const LARGE_STACK: usize = 16 * 1024 * 1024;
/// Long enough for every failed item to reach its resync decision, which
/// needs 4 KiB past it.
const REPEATED: usize = 6 * 1024;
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
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    (0..length)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 32) as u8
        })
        .collect()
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
    out
}

/// What a read of `input` reports, in 4 KiB pieces: each feed's outcome and
/// the final end of the stream.
fn read(input: &[u8], capacity: ReadCapacity) -> String {
    let mut stream = Stream::new(capacity);
    let mut report = String::new();
    for chunk in input.chunks(4096) {
        match stream.feed(chunk, |_| {}) {
            Ok(()) => {}
            Err(error) => {
                write!(report, "{error:?};").expect("a String accepts every write");
                break;
            }
        }
    }
    if let Ok(changes) = stream.result_delta(true, &mut ResultCursor::default(), |_| {}) {
        for change in changes.iter() {
            if matches!(change, PointChange::FileEnd(_) | PointChange::Tail(_)) {
                write!(report, "{change:?};").expect("a String accepts every write");
            }
        }
    }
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
