// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The lane's typed failures.
//!
//! Every variant is a refusal the lane reports and exits non-zero on. A native cause is kept
//! as the error's `source`, and a deterministic verification failure names the exact check.

use std::error::Error;
use std::fmt;
use std::io;

use purrdf_lex::allocation::{Memory, Resident, StorageError};

/// Why the lane stopped.
#[derive(Debug)]
pub enum LaneError {
    /// A filesystem or process-spawn operation failed.
    Io {
        /// What the lane was doing.
        context: String,
        /// The native cause.
        source: io::Error,
    },
    /// A host tool exited unsuccessfully.
    Tool {
        /// The tool's name.
        tool: &'static str,
        /// What it was asked to do.
        context: String,
        /// Its exit status, rendered.
        status: String,
        /// Whatever it wrote to standard error.
        stderr: String,
    },
    /// A SHA-256 differs from its pin.
    Digest {
        /// The object whose bytes were hashed.
        object: String,
        /// The pinned digest.
        expected: String,
        /// The digest of the bytes read.
        actual: String,
    },
    /// An input does not have the shape its pin or the format declares.
    Shape {
        /// The object that is malformed.
        object: String,
        /// How it is malformed.
        detail: String,
    },
    /// A PurRDF engine, writer or reader refused.
    Engine {
        /// What the lane was asking of it.
        context: String,
        /// The native cause.
        source: Box<dyn Error + Send + Sync>,
    },
    /// A corpus-sized buffer the allocator refused. The storage error is held inline and the
    /// context is a static description, so reporting the refusal allocates nothing.
    Storage {
        /// What the lane was reserving, as a literal.
        context: &'static str,
        /// The refusal.
        source: StorageError,
    },
    /// A deterministic acceptance check failed. The lane reports and exits non-zero.
    Verification {
        /// The check that failed.
        check: &'static str,
        /// The evidence.
        detail: String,
    },
}

impl LaneError {
    /// An I/O failure with its context.
    pub fn io(context: impl Into<String>, source: io::Error) -> Self {
        Self::Io {
            context: context.into(),
            source,
        }
    }

    /// An engine refusal with its context.
    pub fn engine(context: impl Into<String>, source: impl Error + Send + Sync + 'static) -> Self {
        Self::Engine {
            context: context.into(),
            source: Box::new(source),
        }
    }

    /// A malformed input.
    pub fn shape(object: impl Into<String>, detail: impl Into<String>) -> Self {
        Self::Shape {
            object: object.into(),
            detail: detail.into(),
        }
    }

    /// A failed acceptance check.
    pub fn verification(check: &'static str, detail: impl Into<String>) -> Self {
        Self::Verification {
            check,
            detail: detail.into(),
        }
    }
}

impl fmt::Display for LaneError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { context, source } => write!(f, "{context}: {source}"),
            Self::Tool {
                tool,
                context,
                status,
                stderr,
            } => write!(f, "{tool} failed ({status}) while {context}: {stderr}"),
            Self::Digest {
                object,
                expected,
                actual,
            } => write!(
                f,
                "{object} has SHA-256 {actual}, but the pin records {expected}; the lane refuses \
                 bytes that are not the pinned corpus"
            ),
            Self::Shape { object, detail } => write!(f, "{object} is malformed: {detail}"),
            Self::Engine { context, source } => write!(f, "{context}: {source}"),
            Self::Storage { context, source } => write!(f, "{context}: {source}"),
            Self::Verification { check, detail } => {
                write!(f, "verification failed ({check}): {detail}")
            }
        }
    }
}

impl Error for LaneError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Engine { source, .. } => Some(source.as_ref()),
            Self::Storage { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// The lane's result type.
pub type LaneResult<T> = Result<T, LaneError>;

/// Grow `values` to hold `required` elements through the workspace's allocation interface, so
/// a corpus-sized buffer the allocator refuses is a [`LaneError`] and not a process abort.
///
/// # Errors
///
/// A [`LaneError::Storage`] naming `what` when the layout overflows or the allocator refuses.
pub fn reserve<T>(values: &mut Vec<T>, required: usize, what: &'static str) -> LaneResult<()> {
    let allocated = values.capacity().saturating_mul(size_of::<T>());
    Memory::resume(&mut Resident, allocated)
        .reserve(values, required)
        .map_err(|source| LaneError::Storage {
            context: what,
            source,
        })
}

/// An empty vector with room for `required` elements, admitted as [`reserve`] admits it.
///
/// # Errors
///
/// As [`reserve`].
pub fn with_capacity<T>(required: usize, what: &'static str) -> LaneResult<Vec<T>> {
    let mut values = Vec::new();
    reserve(&mut values, required, what)?;
    Ok(values)
}
