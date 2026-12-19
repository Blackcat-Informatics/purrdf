// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Structured inspection of validation-boundary refusals.

use purrdf_hash::error::ErrorValue;
use purrdf_testkit::error_capture::Capture;
use purrdf_validate::query::CoordinateInputs;
use purrdf_validate::xpath_regex::{Profile, parse_profile};

/// An unknown regex law reports the name the caller supplied as text data; a
/// known name still parses, so the refusal is not blanket.
#[test]
fn an_unknown_xpath_regex_name_is_reported_with_its_text() {
    let refusal = parse_profile(Some("no-such-law")).unwrap_err();
    let capture = Capture::read(&refusal);
    assert_eq!(capture.code, "unknown-xpath-regex");
    assert!(matches!(
        capture.field("name"),
        ErrorValue::Text("no-such-law")
    ));

    assert!(parse_profile(Some(Profile::ALL[0].name())).is_ok());
}

/// An invalid entropy seed keeps its native integer-parse cause, which names the
/// failure kind; a valid seed is accepted.
#[test]
fn an_invalid_entropy_seed_keeps_its_native_parse_cause() {
    let refusal = CoordinateInputs::from_parts(None, Some("not-a-number")).unwrap_err();
    let capture = Capture::read(&refusal);
    assert_eq!(capture.code, "coordinate-input-entropy-seed");
    let cause = capture.child("cause");
    assert_eq!(cause.code, "std-integer-parse");
    assert_eq!(cause.child("kind").code, "std-integer-kind");

    assert!(CoordinateInputs::from_parts(None, Some("0")).is_ok());
}
