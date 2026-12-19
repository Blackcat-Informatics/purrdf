// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Structured inspection of compression refusals, read without matching their enums.

use purrdf_gts::v2::FrameCompression;
use purrdf_hash::error::ErrorValue;
use purrdf_testkit::error_capture::Capture;
use purrdf_zstd::encoding::{CompressionLevel, CompressionParameters};

/// A level outside the accepted range reports the requested value and both
/// bounds with their signs; the boundary level is still accepted.
#[test]
fn a_refused_compression_level_reports_the_request_and_the_bounds() {
    let requested = CompressionLevel::MAX_LEVEL + 1;
    let refusal = FrameCompression::level(requested).unwrap_err();
    let capture = Capture::read(&refusal);
    assert_eq!(capture.code, "compression-level-out-of-range");
    assert!(
        matches!(capture.field("requested"), ErrorValue::Signed(v) if v == i128::from(requested))
    );
    assert!(
        matches!(capture.field("minimum"), ErrorValue::Signed(v) if v == i128::from(CompressionLevel::MIN_LEVEL))
    );
    assert!(
        matches!(capture.field("maximum"), ErrorValue::Signed(v) if v == i128::from(CompressionLevel::MAX_LEVEL))
    );

    assert!(FrameCompression::level(CompressionLevel::MAX_LEVEL).is_ok());
}

/// An out-of-bounds Zstandard knob reports its parameter, value and the
/// accepted bounds as nested records.
#[test]
fn an_out_of_bounds_zstd_parameter_reports_its_bounds() {
    let refusal = CompressionParameters::builder(CompressionLevel::Level(3))
        .window_log(u32::MAX)
        .build()
        .unwrap_err();
    let capture = Capture::read(&refusal);
    assert_eq!(capture.code, "zstd-parameter-out-of-bounds");
    assert_eq!(capture.child("parameter").code, "zstd-parameter-window-log");
    assert!(matches!(capture.field("value"), ErrorValue::Signed(v) if v == i128::from(u32::MAX)));
    let bounds = capture.child("bounds");
    assert!(matches!(
        (bounds.field("lower_bound"), bounds.field("upper_bound")),
        (ErrorValue::Signed(lower), ErrorValue::Signed(upper)) if lower < upper
    ));

    assert!(
        CompressionParameters::builder(CompressionLevel::Level(3))
            .build()
            .is_ok()
    );
}
