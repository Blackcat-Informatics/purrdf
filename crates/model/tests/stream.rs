// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Bounded records across chunk, borrowing and cancellation boundaries.
use std::{
    future::pending,
    pin::pin,
    task::{Context, Poll, Waker},
};

use purrdf_model::{
    InputLimits,
    cbor::Cbor,
    json::Json,
    stream::{Framing, Reader, Writer},
};
use purrdf_testkit::error_capture::Capture;

fn poll<T>(future: impl Future<Output = T>) -> Poll<T> {
    pin!(future).poll(&mut Context::from_waker(Waker::noop()))
}

#[test]
fn lines_borrow_through_crlf_at_the_exact_limit_and_keep_read_ahead() {
    let mut stream = Reader::new(Framing::Lines, InputLimits { max_bytes: 6 });
    let json = Json::default();
    let mut source = "\"🐈\"\r\nfalse\ntrue".as_bytes();
    assert_eq!(stream.read::<&str>(&json, &mut source).unwrap(), Some("🐈"));
    assert_eq!(
        stream.read::<bool>(&json, &mut source).unwrap(),
        Some(false)
    );
    assert_eq!(stream.read::<bool>(&json, &mut source).unwrap(), Some(true));
    assert_eq!(stream.read::<bool>(&json, &mut source).unwrap(), None);
    let mut invalid = Reader::new(Framing::Lines, InputLimits { max_bytes: 5 });
    assert!(invalid.next_bytes(&mut "\"🐈\"\n".as_bytes()).is_err());
    let mut writer = Writer::new(Framing::Lines, 5);
    assert!(writer.stage(&json, &"🐈").is_err());
    assert_eq!(writer.pending(), b"");
    writer.stage(&json, &false).unwrap();
    assert_eq!(writer.pending(), b"false\n");
    assert!(writer.stage(&json, &true).is_err());
    assert_eq!(writer.pending(), b"false\n");
}

#[test]
fn partial_async_frames_resume_without_replaying_bytes() {
    let mut stream = Writer::new(Framing::LengthPrefixed, 4);
    let codec = Cbor::default();
    stream.stage(&codec, &"cat").unwrap();
    let mut wire = Vec::new();
    assert!(
        poll(stream.drain_async(async |part: &[u8]| {
            if !wire.is_empty() {
                pending::<()>().await;
            }
            wire.extend_from_slice(&part[..3]);
            Ok(3)
        }))
        .is_pending()
    );
    assert_eq!(stream.pending().len(), 9);
    assert!(matches!(
        poll(stream.drain_async(async |part: &[u8]| {
            wire.push(part[0]);
            Ok(1)
        })),
        Poll::Ready(Ok(()))
    ));
    let mut expected = Vec::new();
    purrdf_hash::frame::frame_le(&mut expected, b"\x63cat");
    assert_eq!(wire, expected);
    let mut reader = Reader::new(Framing::LengthPrefixed, InputLimits { max_bytes: 4 });
    let mut source = wire.as_slice();
    let mut bytes = 0;
    assert!(
        poll(reader.read_async::<&str>(&codec, async |out: &mut [u8]| {
            if bytes == 3 {
                pending::<()>().await;
            }
            bytes += 1;
            std::io::Read::read(&mut source, &mut out[..1])
        }))
        .is_pending()
    );
    assert!(matches!(
        poll(reader.read_async::<&str>(&codec, async |out: &mut [u8]| {
            std::io::Read::read(&mut source, &mut out[..1])
        })),
        Poll::Ready(Ok(Some("cat")))
    ));
    assert_eq!(reader.read::<&str>(&codec, &mut source).unwrap(), None);
    for n in [1, 7, 8, 11] {
        let mut short = Reader::new(Framing::LengthPrefixed, InputLimits { max_bytes: 4 });
        let error = short.next_bytes(&mut &wire[..n]).unwrap_err();
        assert_eq!(
            Capture::read(&error).child("cause").code,
            "model-frame-truncated"
        );
    }
    let mut bounded = Reader::new(Framing::LengthPrefixed, InputLimits { max_bytes: 3 });
    let error = bounded.next_bytes(&mut wire.as_slice()).unwrap_err();
    assert_eq!(
        Capture::read(&error).child("cause").code,
        "model-frame-length"
    );
}
