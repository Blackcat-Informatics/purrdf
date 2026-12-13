// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Duplicate-free, bounded JSON decoding shared by JSON-LD contexts and options.

use purrdf_lex::json::Value;

use super::super::ByteLimit;
use crate::RdfDiagnostic;

#[derive(Debug, Clone, Copy)]
pub(super) struct StrictJsonLimits {
    pub(super) bytes: ByteLimit,
    pub(super) depth: usize,
    pub(super) values: usize,
    pub(super) string_bytes: usize,
}

pub(super) fn parse_strict_json(
    bytes: &[u8],
    limits: StrictJsonLimits,
    description: &str,
) -> Result<Value, RdfDiagnostic> {
    if !limits.bytes.admits_usize(bytes.len()) {
        return Err(error(format!(
            "{description} is {} bytes; limit is {}",
            bytes.len(),
            limits.bytes
        )));
    }
    crate::json_number::parse_strict_bounded(
        bytes,
        limits.values,
        limits.depth,
        limits.string_bytes,
    )
    .map_err(|source| reader_error(description, source))
}

/// The refusal for a reader failure: the same words as ever, with the reader's own error
/// kept as the diagnostic's native cause.
fn reader_error(description: &str, source: purrdf_lex::json::Error) -> RdfDiagnostic {
    let result = || {
        use purrdf_lex::allocation::{Memory, Resident};
        let mut resident = Resident;
        let mut memory = Memory::new(&mut resident);
        let diagnostic = RdfDiagnostic::try_error_with_memory(
            "jsonld-json-input",
            &format_args!("parse {description}: {source}"),
            &mut memory,
        )?;
        let cause = purrdf_lex::allocation::retain_native_cause(source)?;
        diagnostic.with_native_cause(cause, &mut memory)
    };
    result().unwrap_or_else(RdfDiagnostic::from)
}

fn error(message: impl Into<String>) -> RdfDiagnostic {
    RdfDiagnostic::error("jsonld-json-input", message)
}
