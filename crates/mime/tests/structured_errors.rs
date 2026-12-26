// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Exact transfer refusal coordinates from the original covered message.

use purrdf_mime::{Limits, Profile, SourceDocument, Vocabulary, analyze};
use purrdf_testkit::error_capture::Capture;
use thin_rust_error::ErrorValue;

fn attachment_refusal_keeps_part_and_absolute_offset() {
    let profile = Profile::new(
        "inspection",
        Vocabulary::under("https://example.org/mime#").unwrap(),
        Limits::unbounded(),
    )
    .unwrap();
    let source = b"Content-Transfer-Encoding: base64\r\n\r\nY===";
    let document = analyze(
        SourceDocument {
            id: "urn:example:mail",
            bytes: source,
        },
        &profile,
    )
    .unwrap();
    let error = document.decoded_attachment(0).unwrap_err();
    drop(document);
    let captured = Capture::read(&error);
    assert_eq!(captured.code, "mime-transfer");
    assert_eq!(
        captured.child("cause").child("cause").code,
        "binary-invalid-lexical"
    );
    assert!(matches!(captured.field("part"), ErrorValue::Unsigned(0)));
    assert!(matches!(captured.field("at"), ErrorValue::ByteCount(37)));
    assert!(matches!(
        captured.field("reason"),
        ErrorValue::Text("malformed base64 groups or padding")
    ));
    let valid = analyze(
        SourceDocument {
            id: "urn:example:mail",
            bytes: b"Content-Transfer-Encoding: base64\r\n\r\nYQ==",
        },
        &profile,
    )
    .unwrap();
    assert_eq!(valid.decoded_attachment(0).unwrap().bytes, b"a");
    for (source, code, token) in [
        (
            b"Content-Transfer-Encoding: quoted-printable\r\n\r\n=ZZ".as_slice(),
            "hex-invalid-digit",
            None,
        ),
        (
            b"Content-Transfer-Encoding: quoted-printable\r\n\r\n=\xffA",
            "std-utf8",
            None,
        ),
        (
            b"Content-Transfer-Encoding: (comment) X-Unknown\r\n\t(end)\r\n\r\nx",
            "mime-transfer-unknown",
            Some(b"X-Unknown".as_slice()),
        ),
        (
            b"Content-Transfer-Encoding: X-Unknown extra\r\n\r\nx",
            "mime-transfer-unknown",
            Some(b" X-Unknown extra".as_slice()),
        ),
    ] {
        let error = analyze(
            SourceDocument {
                id: "urn:example:mail",
                bytes: source,
            },
            &profile,
        )
        .unwrap()
        .decoded_attachment(0)
        .unwrap_err();
        let cause = Capture::read(&error).child("cause");
        if let Some(token) = token {
            assert_eq!(cause.code, code);
            assert!(matches!(
                cause.field("token"),
                ErrorValue::Bytes(bytes) if bytes == token
            ));
        } else {
            assert_eq!(cause.child("cause").code, code);
        }
    }
    let bad_namespace = Vocabulary::under("https://example.org/mime").unwrap_err();
    assert!(matches!(
        Capture::read(&bad_namespace).field("base"),
        ErrorValue::Identifier("https://example.org/mime")
    ));
    let bad_term = profile.vocabulary().term("Missing").unwrap_err();
    assert!(matches!(
        Capture::read(&bad_term).field("local"),
        ErrorValue::Text("Missing")
    ));
    assert!(profile.vocabulary().term("Document").is_ok());
}

purrdf_testkit::harness_main!(attachment_refusal_keeps_part_and_absolute_offset);
