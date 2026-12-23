// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Independent engines for the community corpus: pinned acquisition, the process
//! protocol every engine is driven through, the loopback endpoint that answers
//! SERVICE requests, and the triage ledger that explains every disagreement.
//!
//! Nothing here vendors an engine. [`acquire`] fetches each pinned artifact by
//! digest into a caller-chosen new directory, verifies the upstream signature,
//! installs the engines there and writes an [`Engines`] description that
//! [`Engines::load`] reads back for a run.

use std::fmt;
use std::path::PathBuf;

mod acquire;
mod endpoint;
mod invoke;
mod pins;
mod probe;
mod triage;

pub use acquire::{acquire, sha256_file};
pub use endpoint::{Declared, Endpoint};
pub use invoke::{Adapter, Engine, Engines, Reply};
pub use pins::{Archive, Pins};
pub use probe::{probe_lexical_forms, require_lexical_forms};
pub use triage::{Classification, Disagreement, Entry, Triage, disagreements};

/// Reads the string value of `name` from a pin or engine record.
///
/// # Errors
/// Returns [`EngineError::Pins`] when `name` is absent or its value is not a string.
pub(super) fn text(value: &purrdf_lex::json::Value, name: &str) -> Result<String, EngineError> {
    value
        .get(name)
        .and_then(purrdf_lex::json::Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| EngineError::Pins(format!("`{name}` is absent or not a string")))
}

/// A failure of acquisition, of an engine process, or of the triage ledger.
#[derive(Debug)]
pub enum EngineError {
    /// A file or process could not be read, written or started.
    Io {
        /// What was being done, with the path or program.
        context: String,
        /// The operating-system cause.
        source: std::io::Error,
    },
    /// The pin file or the engine description is malformed.
    Pins(String),
    /// A pinned SHACL validation case could not be prepared for replay.
    ShaclManifest(purrdf_shacl_conformance::report_grading::RecGradingError),
    /// An acquired artifact does not have the pinned digest.
    Digest {
        /// The artifact name.
        artifact: String,
        /// The pinned SHA-256.
        expected: String,
        /// The SHA-256 of the bytes received.
        actual: String,
    },
    /// A required host tool failed or is absent.
    Tool {
        /// The program.
        program: PathBuf,
        /// What happened, with the tool's own output.
        detail: String,
    },
    /// An engine replied outside the process protocol.
    Protocol {
        /// The engine name.
        engine: String,
        /// What was wrong with the reply.
        detail: String,
    },
    /// The triage ledger and a run disagree.
    Triage(String),
}

impl fmt::Display for EngineError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { context, source } => write!(formatter, "{context}: {source}"),
            Self::Pins(detail) => write!(formatter, "pins: {detail}"),
            Self::ShaclManifest(error) => write!(formatter, "pins: {error}"),
            Self::Digest {
                artifact,
                expected,
                actual,
            } => write!(
                formatter,
                "{artifact}: SHA-256 {actual} differs from the pinned {expected}"
            ),
            Self::Tool { program, detail } => {
                write!(formatter, "{}: {detail}", program.display())
            }
            Self::Protocol { engine, detail } => write!(formatter, "engine {engine}: {detail}"),
            Self::Triage(detail) => write!(formatter, "triage: {detail}"),
        }
    }
}

impl std::error::Error for EngineError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::ShaclManifest(error) => Some(error),
            _ => None,
        }
    }
}

impl EngineError {
    pub(crate) fn io(context: impl Into<String>, source: std::io::Error) -> Self {
        Self::Io {
            context: context.into(),
            source,
        }
    }
}
