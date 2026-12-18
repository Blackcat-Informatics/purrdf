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
