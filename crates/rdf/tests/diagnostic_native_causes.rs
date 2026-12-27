// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! A codec refusal keeps the original native cause beside its message.

use purrdf_rdf::parse_dataset;
use purrdf_testkit::error_capture::Capture;

/// An unusable base IRI is refused with the IRI error attached as the native
/// cause, so a consumer reads its typed fields rather than the message; a
/// usable base parses the same document.
#[test]
fn an_unusable_base_iri_keeps_its_native_iri_error() {
    let refusal = parse_dataset(b"", "text/turtle", Some("not an iri")).unwrap_err();
    assert!(refusal.message.contains("invalid base IRI"));
    let capture = Capture::read(&refusal);
    let cause = capture.child("attachments").child("native_cause");
    assert!(
        cause.code.starts_with("iri"),
        "unexpected code {}",
        cause.code
    );

    let accepted = parse_dataset(b"", "text/turtle", Some("https://example.org/base"));
    assert!(accepted.is_ok());
}

/// A refused controlled parse reports the base and the prefix declarations in
/// force at the refusal; a document with no directive reports an absent base and
/// an empty list.
#[test]
fn a_parse_refusal_reports_the_directives_in_force() {
    use purrdf_rdf::{NativeRdfFormat, parse_dataset_controlled};
    use std::convert::Infallible;
    use thin_rust_error::ErrorValue;
    let refuse = |source: &'static [u8]| {
        let Err(refusal) = parse_dataset_controlled(
            source,
            NativeRdfFormat::Turtle,
            None,
            purrdf_lex::allocation::Resident,
            |_| Ok::<(), Infallible>(()),
        ) else {
            panic!("the document is not Turtle");
        };
        refusal
    };
    let refusal = refuse(
        b"@base <https://example.org/b/> .\n@prefix ex: <https://example.org/> .\nex:a ex:b <<<<",
    );
    let capture = Capture::read(&refusal);
    assert!(matches!(
        capture.field("base"),
        ErrorValue::Identifier("https://example.org/b/")
    ));
    let prefixes = capture.records("prefixes");
    assert_eq!(prefixes.len(), 1);
    assert!(matches!(
        prefixes[0].field("prefix"),
        ErrorValue::Text("ex")
    ));
    assert!(matches!(
        prefixes[0].field("namespace"),
        ErrorValue::Identifier("https://example.org/")
    ));

    let bare = refuse(b"<<<<");
    let capture = Capture::read(&bare);
    assert!(matches!(capture.field("base"), ErrorValue::Absent));
    assert!(capture.records("prefixes").is_empty());
}
