// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Structured inspection of command-line refusals.

use std::ffi::OsString;

use purrdf_args::{Arg, Kind, Meta, Outcome, Spec, parse_spec};
use purrdf_hash::error::ErrorValue;
use purrdf_testkit::error_capture::Capture;

const META: Meta = Meta {
    name: "tool",
    version: "1",
    about: "a test command",
};

fn spec() -> Spec {
    Spec {
        args: vec![Arg::new("mode", Kind::Value, "MODE", "the mode").long("mode")],
        groups: Vec::new(),
        subcommands: None,
    }
}

fn argv(words: &[&str]) -> Vec<OsString> {
    words.iter().map(OsString::from).collect()
}

/// An unknown option is reported with its spelling as text data and the usage
/// text as a message; a declared option still parses.
#[test]
fn an_unknown_option_is_reported_with_its_spelling() {
    let Err(Outcome::Usage(refusal)) = parse_spec(&argv(&["--nope"]), &META, &spec()) else {
        panic!("an undeclared option must be refused");
    };
    let capture = Capture::read(&refusal);
    assert_eq!(capture.code, "usage");
    assert!(matches!(capture.field("usage"), ErrorValue::Message(_)));
    let kind = capture.child("kind");
    assert_eq!(kind.code, "usage-unknown-argument");
    assert!(matches!(kind.field("argument"), ErrorValue::Text("--nope")));

    assert!(parse_spec(&argv(&["--mode", "fast"]), &META, &spec()).is_ok());
}

/// A missing value reports its option and an empty list of legal values.
#[test]
fn a_missing_value_reports_the_option_and_its_legal_values() {
    let Err(Outcome::Usage(refusal)) = parse_spec(&argv(&["--mode"]), &META, &spec()) else {
        panic!("a value option without a value must be refused");
    };
    let kind = Capture::read(&refusal).child("kind");
    assert_eq!(kind.code, "usage-missing-value");
    assert!(matches!(kind.field("option"), ErrorValue::Text(_)));
    assert!(kind.records("legal").is_empty());
}
