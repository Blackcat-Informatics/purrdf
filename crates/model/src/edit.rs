// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Source-bound scalar changes shared by the document carriers.
//! Paths refer to decoded source keys and zero-based sequence indices.

use crate::{ModelError, ModelPath, PathStep, Scalar, Sink};
use purrdf_lex::allocation::{Memory, Resident, StorageError};
use std::{borrow::Cow, ops::Range};

/// One change against the original source. An empty batch preserves every byte.
/// Values use the common text, Boolean, integer and finite float syntax.
#[derive(Debug)]
pub enum Edit<'a> {
    /// Replace one existing scalar at an exact path.
    Set(&'a [PathStep<'a>], Scalar<'a>),
    /// Insert an absent scalar field in the mapping at an exact path. An empty
    /// path names the root mapping.
    Insert(&'a [PathStep<'a>], &'a str, Scalar<'a>),
}

impl<'a> Edit<'a> {
    /// The source path of the scalar to replace, or of the mapping that
    /// receives the new field.
    #[must_use]
    pub const fn path(&self) -> &'a [PathStep<'a>] {
        match self {
            Self::Set(steps, _) | Self::Insert(steps, ..) => steps,
        }
    }
}

/// The byte positions of an ambiguous or unsupported source change.
#[derive(Debug, Copy, Clone)]
pub struct Conflict {
    /// First occurrence or affected location.
    pub at: usize,
    /// Conflicting occurrence, or the same location for a structural refusal.
    pub other: usize,
    /// Structural requirement that failed.
    pub expected: &'static str,
}

impl std::fmt::Display for Conflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "expected {} at bytes {} and {}",
            self.expected, self.at, self.other
        )
    }
}
impl std::error::Error for Conflict {}
impl purrdf_hash::error::StructuredError for Conflict {
    purrdf_hash::error_visit! {
        @record self { at, other, expected } => "model-edit-conflict" {
            "first" => ByteCount(self.at as u128), "other" => ByteCount(self.other as u128), "expected" => Text(self.expected)
        }
    }
}

/// Report a located structural conflict as the native model cause.
pub fn conflict(at: usize, other: usize, expected: &'static str) -> ModelError {
    ModelError::malformed(
        &ModelPath::root(),
        expected,
        Conflict {
            at,
            other,
            expected,
        },
    )
}

/// A scalar token or a position for a new mapping entry in the source.
#[derive(Debug)]
pub enum Location<'a> {
    /// Complete byte range, including any string delimiters.
    Token(Range<usize>),
    /// An unbraced flow pair that needs braces around both fields.
    FlowPair(Range<usize>),
    /// An insertion and its carrier-specific punctuation.
    Member {
        /// Byte position of the new entry.
        at: usize,
        /// Carrier syntax before the new field name.
        prefix: Cow<'a, str>,
        /// Punctuation between key and scalar.
        separator: &'static str,
        /// Punctuation after the scalar.
        suffix: &'static str,
        /// Indentation of the following source line.
        indent: Cow<'a, str>,
    },
}

#[derive(Debug)]
struct OutputLimit {
    attempted: u128,
    limit: usize,
}

impl std::fmt::Display for OutputLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "edit requires {} bytes, above the {}-byte limit",
            self.attempted, self.limit
        )
    }
}
impl std::error::Error for OutputLimit {}
impl purrdf_hash::error::StructuredError for OutputLimit {
    purrdf_hash::error_visit! {
        @record self { attempted, limit } => "model-edit-output-limit" {
            "attempted" => ByteCount(self.attempted), "limit" => ByteCount(self.limit as u128)
        }
    }
}

struct Output {
    bytes: Vec<u8>,
    limit: usize,
}

impl Output {
    fn append(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        let attempted = self.bytes.len() as u128 + bytes.len() as u128;
        if attempted > self.limit as u128 {
            return Err(purrdf_hash::error::io_error(
                std::io::ErrorKind::FileTooLarge,
                OutputLimit {
                    attempted,
                    limit: self.limit,
                },
            ));
        }
        crate::stream::append(&mut self.bytes, bytes, self.limit)
    }

    fn quoted(&mut self, text: &str) -> Result<(), ModelError> {
        use purrdf_lex::json_escape::{JsonEscapes, try_escape_body};
        // All three carriers accept Unicode escapes. TOML forbids raw DEL.
        let sink = |cause| ModelError::sink(&ModelPath::root(), cause);
        self.append(b"\"").map_err(sink)?;
        try_escape_body(text, JsonEscapes::Controls, |part| {
            self.append(part.as_bytes())
        })
        .map_err(sink)?;
        self.append(b"\"").map_err(sink)
    }

    fn scalar(&mut self, value: &Scalar<'_>) -> Result<(), ModelError> {
        let json = crate::json::Json::default();
        match value {
            Scalar::Text(text) => self.quoted(text),
            Scalar::Char(ch) => self.quoted(ch.encode_utf8(&mut [0; 4])),
            Scalar::Bool(v) => crate::encode(&json, v, self),
            Scalar::Signed(v) => crate::encode(&json, v, self),
            Scalar::Unsigned(v) => crate::encode(&json, v, self),
            Scalar::Float32(v) => crate::encode(&json, v, self),
            Scalar::Float64(v) => crate::encode(&json, v, self),
            _ => Err(ModelError::mismatch(
                &ModelPath::root(),
                "text, Boolean or number",
            )),
        }
    }
}

impl Sink for Output {
    fn write_some(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.append(bytes)?;
        Ok(bytes.len())
    }
}

fn storage(cause: StorageError) -> ModelError {
    ModelError::storage(&ModelPath::root(), cause)
}

/// Line ending of the first source line, defaulting to LF.
pub fn newline(source: &str) -> &'static str {
    match source.find(['\r', '\n']).map(|at| &source.as_bytes()[at..]) {
        Some([b'\r', b'\n', ..]) => "\r\n",
        Some([b'\r', ..]) => "\r",
        _ => "\n",
    }
}

/// Resolve a sequence of source steps to an escaped JSON pointer.
/// # Errors
/// Returns a storage refusal when the address cannot be retained.
pub fn pointer(steps: &[PathStep<'_>]) -> Result<String, ModelError> {
    child_pointer(steps, None)
}

/// Resolve source steps and an optional trailing key to an escaped JSON pointer.
/// # Errors
/// Returns a storage refusal when the address cannot be retained.
pub fn child_pointer(steps: &[PathStep<'_>], key: Option<&str>) -> Result<String, ModelError> {
    let mut address = String::new();
    let mut resident = Resident;
    let mut memory = Memory::new(&mut resident);
    for step in steps {
        let digits;
        let token = match *step {
            PathStep::Field(name) | PathStep::Key(name) => name,
            PathStep::Index(index) => {
                digits = memory.format(&index).map_err(storage)?;
                &digits
            }
        };
        purrdf_lex::json_pointer::push_token_with_memory(&mut address, token, &mut memory)
            .map_err(storage)?;
    }
    if let Some(key) = key {
        purrdf_lex::json_pointer::push_token_with_memory(&mut address, key, &mut memory)
            .map_err(storage)?;
    }
    Ok(address)
}

enum Replacement<'a> {
    Scalar(&'a Scalar<'a>),
    Member {
        prefix: Cow<'a, str>,
        name: &'a str,
        separator: &'static str,
        value: &'a Scalar<'a>,
        suffix: &'static str,
        indent: Cow<'a, str>,
    },
    CloseBrace,
}

/// Apply changes to immutable byte ranges, copying untouched runs once.
/// The carrier resolves paths in the original document and validates the result.
/// # Errors
/// Refuses overlapping or invalid ranges, excess output and storage failures.
pub fn apply<'a>(
    source: &'a str,
    edits: &[Edit<'_>],
    maximum: u64,
    mut locate: impl FnMut(&Edit<'_>) -> Result<Location<'a>, ModelError>,
) -> Result<Cow<'a, str>, ModelError> {
    if edits.is_empty() {
        return Ok(Cow::Borrowed(source));
    }
    let mut changes = Vec::new();
    for edit in edits {
        let (span, replacement) = match (locate(edit)?, edit) {
            (Location::Token(range), Edit::Set(_, value)) => (range, Replacement::Scalar(value)),
            (Location::FlowPair(pair), Edit::Insert(_, name, value)) => {
                if pair.is_empty() || source.get(pair.clone()).is_none() {
                    return Err(conflict(pair.start, pair.end, "flow pair"));
                }
                // Leave the original pair available for disjoint scalar edits.
                Resident::push(&mut changes, (pair.end..pair.end, Replacement::CloseBrace))
                    .map_err(storage)?;
                (
                    pair.start..pair.start,
                    Replacement::Member {
                        prefix: Cow::Borrowed("{"),
                        name,
                        separator: ": ",
                        value,
                        suffix: ", ",
                        indent: Cow::Borrowed(""),
                    },
                )
            }
            (
                Location::Member {
                    at,
                    prefix,
                    separator,
                    suffix,
                    indent,
                },
                Edit::Insert(_, name, value),
            ) => (
                at..at,
                Replacement::Member {
                    prefix,
                    name,
                    separator,
                    value,
                    suffix,
                    indent,
                },
            ),
            _ => return Err(conflict(0, 0, "matching source location")),
        };
        if source.get(span.clone()).is_none() {
            return Err(conflict(span.start, span.end, "source token"));
        }
        Resident::push(&mut changes, (span, replacement)).map_err(storage)?;
    }
    changes.sort_unstable_by_key(|(span, ..)| span.start);
    for pair in changes.windows(2) {
        let (left, right) = (&pair[0].0, &pair[1].0);
        if left.contains(&right.start) || left.start == right.start {
            return Err(conflict(left.start, right.start, "disjoint edits"));
        }
    }
    let mut output = Output {
        bytes: Vec::new(),
        limit: usize::try_from(maximum).unwrap_or(usize::MAX),
    };
    let sink = |cause| ModelError::sink(&ModelPath::root(), cause);
    let mut previous = 0;
    for (span, replacement) in changes {
        output
            .append(&source.as_bytes()[previous..span.start])
            .map_err(sink)?;
        match replacement {
            Replacement::CloseBrace => output.append(b"}").map_err(sink)?,
            Replacement::Scalar(value) => output.scalar(value)?,
            Replacement::Member {
                prefix,
                name,
                separator,
                value,
                suffix,
                indent,
            } => {
                output.append(prefix.as_bytes()).map_err(sink)?;
                output.quoted(name)?;
                output.append(separator.as_bytes()).map_err(sink)?;
                output.scalar(value)?;
                output.append(suffix.as_bytes()).map_err(sink)?;
                output.append(indent.as_bytes()).map_err(sink)?;
            }
        }
        previous = span.end;
    }
    output
        .append(&source.as_bytes()[previous..])
        .map_err(sink)?;
    String::from_utf8(output.bytes)
        .map(Cow::Owned)
        .map_err(|error| {
            ModelError::malformed(&ModelPath::root(), "UTF-8 document", error.utf8_error())
        })
}
