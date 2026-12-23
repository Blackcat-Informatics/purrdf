// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Structured inspection of a refused Zstandard compression level.

use super::writer::CompressionLevelError;
use purrdf_zstd::encoding::CompressionLevel;

impl purrdf_hash::error::StructuredError for CompressionLevelError {
    fn visit<'error>(&'error self, visitor: &mut dyn purrdf_hash::error::ErrorVisitor<'error>) {
        use purrdf_hash::error::ErrorValue;
        visitor.variant("compression-level-out-of-range");
        visitor.value(
            Some("requested"),
            ErrorValue::Signed(i128::from(self.requested())),
        );
        visitor.value(
            Some("minimum"),
            ErrorValue::Signed(i128::from(CompressionLevel::MIN_LEVEL)),
        );
        visitor.value(
            Some("maximum"),
            ErrorValue::Signed(i128::from(CompressionLevel::MAX_LEVEL)),
        );
    }
}
