// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Structured inspection of core refusals, read by a consumer that matches no enum.

use purrdf_core::ContentDigest;
use purrdf_core::artifact::{ArtifactError, ArtifactSpec, ArtifactView};
use purrdf_core::csv::{self, CsvErrorKind, Dialect};
use purrdf_hash::error::ErrorValue;
use purrdf_testkit::error_capture::Capture;

const SPEC: ArtifactSpec = ArtifactSpec {
    magic: *b"PURRTEST",
    format_version: 3,
    section_count: 2,
};

/// A real parse refusal reports its variant and a field the consumer reads by name.
#[test]
fn a_refused_csv_row_reports_its_kind_and_position() {
    let error = csv::read_table(&Dialect::RFC4180, b"a,b\nc\n").unwrap_err();
    assert_eq!(
        error.kind(),
        &CsvErrorKind::UnequalLengths {
            expected: 2,
            found: 1
        }
    );
    let capture = Capture::read(&error);
    assert_eq!(capture.code, "csv");
    let kind = capture.child("kind");
    assert_eq!(kind.code, "csv-unequal-lengths");
    assert!(matches!(kind.field("expected"), ErrorValue::Unsigned(2)));
    assert!(matches!(kind.field("found"), ErrorValue::Unsigned(1)));
    let position = capture.child("position");
    assert_eq!(position.code, "csv-position");
    assert!(matches!(position.field("row"), ErrorValue::Unsigned(row) if row > 0));
}

/// A wrong version and a short buffer are distinct variants; the version keeps
/// its full width.
#[test]
fn artifact_refusals_report_their_variant_and_fields() {
    let mut bytes = vec![0_u8; 64];
    bytes[..8].copy_from_slice(&SPEC.magic);
    let refusal = ArtifactView::from_bytes(SPEC, &bytes).unwrap_err();
    let capture = Capture::read(&refusal);
    assert_eq!(capture.code, "artifact-unsupported-version");

    let short = ArtifactView::from_bytes(SPEC, b"x").unwrap_err();
    assert_eq!(Capture::read(&short).code, "artifact-truncated");

    let wide = ArtifactError::UnsupportedVersion(u32::MAX);
    let capture = Capture::read(&wide);
    assert_eq!(capture.code, "artifact-unsupported-version");
    assert!(
        matches!(capture.field("version"), ErrorValue::Unsigned(v) if v == u128::from(u32::MAX))
    );
    let mismatch = ArtifactError::ContainerDigestMismatch {
        expected: [1; 32],
        computed: [2; 32],
    };
    let capture = Capture::read(&mismatch);
    assert!(matches!(capture.field("expected"), ErrorValue::Bytes(b) if b == [1; 32]));
    assert!(matches!(capture.field("computed"), ErrorValue::Bytes(b) if b == [2; 32]));
}

/// Nested owners stay borrowed and visitable: a digest pair and a term.
#[test]
fn bundle_and_pipeline_refusals_keep_nested_owners() {
    use purrdf_core::bundle::BundleError;
    let stored = ContentDigest::of(b"stored");
    let actual = ContentDigest::of(b"actual");
    let error = BundleError::DigestMismatch { stored, actual };
    let capture = Capture::read(&error);
    assert_eq!(capture.code, "bundle-digest-mismatch");
    let first = capture.child("stored");
    let second = capture.child("actual");
    assert_eq!(first.code, "content-digest-sha256");
    assert_eq!(second.code, "content-digest-sha256");

    let missing = BundleError::MissingBlob {
        blob_id: stored,
        path: "a/b".to_owned(),
    };
    let capture = Capture::read(&missing);
    assert!(matches!(capture.field("path"), ErrorValue::Text("a/b")));
    // A neighbouring variant is a different code with its own fields.
    assert_eq!(
        Capture::read(&BundleError::AbsolutePath {
            path: "/x".to_owned()
        })
        .code,
        "bundle-absolute-path"
    );
}

/// A diagnostic built from a native error keeps the rendered message for
/// presentation and the original typed error for inspection.
#[test]
fn a_diagnostic_from_a_native_error_keeps_the_original_cause() {
    use purrdf_core::{RdfDiagnostic, TermLookupError};
    let diagnostic = RdfDiagnostic::from_native_cause(
        "example-lookup",
        TermLookupError::<std::convert::Infallible>::ForeignId,
    );
    assert_eq!(diagnostic.code, "example-lookup");
    let capture = Capture::read(&diagnostic);
    assert_eq!(capture.code, "rdf-diagnostic");
    let cause = capture.child("attachments").child("native_cause");
    assert_eq!(cause.code, "term-lookup-foreign-id");

    // A diagnostic made from text alone has no attachment to inspect.
    let plain = RdfDiagnostic::error("example-text", "text only");
    assert!(matches!(
        Capture::read(&plain).field("attachments"),
        ErrorValue::Absent
    ));
}

/// A relative graph IRI refused by a mutable dataset keeps its code and
/// presentation and carries the IRI failure as the native cause; an absolute
/// neighbour is accepted.
#[test]
fn a_relative_graph_iri_refusal_carries_the_iri_failure_as_its_cause() {
    use purrdf_core::term_fixture::empty_dataset;
    use purrdf_core::{MutableDataset, RdfDiagnostic, TermValue};
    use std::error::Error;
    let mut mutable = MutableDataset::new(empty_dataset());
    assert_eq!(
        mutable.declare_named_graph(TermValue::iri("https://example.org/g")),
        Ok(true)
    );
    let refused: RdfDiagnostic = mutable
        .declare_named_graph(TermValue::Iri("relative".to_owned()))
        .unwrap_err();
    assert_eq!(refused.code, "iri-relative-no-base");
    assert!(refused.presentation().is_some());
    assert!(
        refused
            .source()
            .is_some_and(|cause| cause.is::<purrdf_iri::IriError>())
    );
}
