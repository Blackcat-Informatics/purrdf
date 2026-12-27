// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! A facet finding and a refused operation are distinct traversal outcomes.

use purrdf_core::xsd_regex::xpath;

#[derive(Debug, Clone)]
pub(super) enum CheckError {
    Violation(String),
    Operational(crate::ValidationError),
}

impl thin_rust_error::StructuredError for CheckError {
    thin_rust_error::error_visit! {
        Violation(reason) => "shex-check-violation" { "reason" => Text(reason) },
        Operational(cause) => "shex-check-operational" { "cause" => Cause(cause) },
    }
}

thin_rust_error::variant_from!(CheckError { Violation(String), Operational(crate::ValidationError) });

impl CheckError {
    pub(super) fn pattern(error: xpath::Error, pattern: &str, flags: &str) -> Self {
        if error.is_operational() {
            Self::Operational(error.into())
        } else {
            Self::Violation(format!("invalid pattern /{pattern}/{flags}: {error}"))
        }
    }
}
