// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::{fmt, str::Utf8Error};

use purrdf_iri::percent::PercentError;
use purrdf_lex::allocation::{Memory, Resident, StorageError};
use purrdf_sparql_algebra::ParseError;

/// Why the operation text could not be classified or parsed.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum OperationRefusal {
    /// Original lexical or grammar refusal.
    Parse(Box<ParseError>),
    /// Parser storage refusal, retained without allocating another box.
    Storage(StorageError),
    /// The first word after the prologue does not introduce a query.
    ExpectedQueryForm {
        /// Token text as written.
        word: String,
        /// Byte offset of the token.
        at: usize,
    },
    /// No query form followed the prologue.
    MissingQueryForm,
}

impl From<ParseError> for OperationRefusal {
    fn from(error: ParseError) -> Self {
        match error {
            ParseError::Storage(error) => Self::Storage(error),
            error => Memory::new(&mut Resident)
                .boxed(error)
                .map_or_else(Self::Storage, Self::Parse),
        }
    }
}

impl fmt::Display for OperationRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Parse(error) => error.fmt(f),
            Self::Storage(error) => ParseError::Storage(*error).fmt(f),
            Self::ExpectedQueryForm { word, .. } => write!(
                f,
                "expected SELECT, CONSTRUCT, ASK or DESCRIBE after the prologue, found `{word}`"
            ),
            Self::MissingQueryForm => f.write_str(
                "no query form (SELECT, CONSTRUCT, ASK or DESCRIBE) follows the prologue",
            ),
        }
    }
}

thin_rust_error::error_sources!(OperationRefusal, patterns
    Self::Parse(error) => error.as_ref(),
    Self::Storage(error) => error,
);

impl thin_rust_error::StructuredError for OperationRefusal {
    thin_rust_error::error_visit! {
        Parse(cause) => "sparql-protocol-parse" { "cause" => Cause(cause.as_ref()) },
        Storage(cause) => "sparql-protocol-parse-storage" { "cause" => Cause(cause) },
        ExpectedQueryForm { word, at } => "sparql-protocol-expected-query-form" {
            "word" => Text(word), "at" => ByteCount(*at as u128),
        },
        MissingQueryForm => "sparql-protocol-missing-query-form" {},
    }
}

/// Why a URL-encoded request failed to decode.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FormRefusal {
    /// The raw form body is not UTF-8.
    Body(Utf8Error),
    /// An encoded parameter name or value failed to decode.
    Component {
        /// Original encoded component.
        input: String,
        /// Native percent decoder refusal, with a component-local offset.
        cause: PercentError,
    },
}

impl fmt::Display for FormRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Body(error) => write!(
                f,
                "the form body is not UTF-8 (invalid byte sequence at offset {})",
                error.valid_up_to()
            ),
            Self::Component { input, cause } => {
                write!(f, "`{input}` is not form-urlencoded: {cause}")
            }
        }
    }
}

impl std::error::Error for FormRefusal {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Body(error) => Some(error),
            Self::Component { cause, .. } => Some(cause),
        }
    }
}

impl thin_rust_error::StructuredError for FormRefusal {
    thin_rust_error::error_visit! {
        Body(cause) => "sparql-protocol-form-body" { "cause" => Cause(cause) },
        Component { input, cause } => "sparql-protocol-form-component" {
            "input" => Text(input), "cause" => Cause(cause),
        },
    }
}
