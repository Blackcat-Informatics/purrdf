// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Source-bound scalar changes shared by the document carriers.
//! Paths refer to decoded source keys and zero-based sequence indices.

use crate::{ModelError, ModelPath, PathStep, Scalar};
use purrdf_lex::allocation::{Memory, Resident, StorageError};
use std::{borrow::Cow, ops::Range};

/// One change against the original source. An empty batch preserves every byte.
/// Values use the common text, Boolean, integer and finite float syntax.
#[derive(Debug)]
pub enum Edit<'a> {
    /// Replace one existing scalar at an exact path.
    Set(&'a [PathStep<'a>], Scalar<'a>),
    /// Insert an absent scalar field in the root mapping.
    Insert(&'a str, Scalar<'a>),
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

/// Render a scalar in the common syntax accepted by the three carriers.
/// # Errors
/// Returns a model refusal for other shapes or an output storage failure.
pub fn token(value: &Scalar<'_>) -> Result<String, ModelError> {
    let mut bytes = Vec::new();
    let json = crate::json::Json::default();
    match value {
        Scalar::Text(text) => crate::encode(&json, &text.as_ref(), &mut bytes)?,
        Scalar::Char(ch) => crate::encode(&json, ch, &mut bytes)?,
        Scalar::Bool(v) => crate::encode(&json, v, &mut bytes)?,
        Scalar::Signed(v) => crate::encode(&json, v, &mut bytes)?,
        Scalar::Unsigned(v) => crate::encode(&json, v, &mut bytes)?,
        Scalar::Float32(v) => crate::encode(&json, v, &mut bytes)?,
        Scalar::Float64(v) => crate::encode(&json, v, &mut bytes)?,
        _ => {
            return Err(ModelError::mismatch(
                &ModelPath::root(),
                "text, Boolean or number",
            ));
        }
    }
    String::from_utf8(bytes).map_err(|_| ModelError::mismatch(&ModelPath::root(), "UTF-8 scalar"))
}

/// Render an insertion including its key and surrounding separators.
/// # Errors
/// Returns a scalar encoding or storage refusal.
pub fn member(
    name: &str,
    value: &Scalar<'_>,
    prefix: &str,
    separator: &str,
    suffix: &str,
) -> Result<String, ModelError> {
    let key = token(&Scalar::Text(Cow::Borrowed(name)))?;
    let value = token(value)?;
    Memory::new(&mut Resident)
        .format(&format_args!("{prefix}{key}{separator}{value}{suffix}"))
        .map_err(storage)
}

fn storage(cause: StorageError) -> ModelError {
    ModelError::storage(&ModelPath::root(), cause)
}

/// Line ending of the first source line, defaulting to LF.
pub fn newline(source: &str) -> &'static str {
    if source
        .split_once('\n')
        .is_some_and(|(first, _)| first.ends_with('\r'))
    {
        "\r\n"
    } else {
        "\n"
    }
}

/// Resolve a sequence of source steps to an escaped JSON pointer.
/// # Errors
/// Returns a storage refusal when the address cannot be retained.
pub fn pointer(steps: &[PathStep<'_>]) -> Result<String, ModelError> {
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
    Ok(address)
}

/// Apply changes to immutable byte ranges, copying untouched runs once.
/// The carrier resolves paths in the original document and validates the result.
/// # Errors
/// Refuses overlapping or invalid ranges, excess output and storage failures.
pub fn apply<'a>(
    source: &'a str,
    edits: &[Edit<'_>],
    maximum: u64,
    mut locate: impl FnMut(&Edit<'_>) -> Result<(Range<usize>, String), ModelError>,
) -> Result<Cow<'a, str>, ModelError> {
    if edits.is_empty() {
        return Ok(Cow::Borrowed(source));
    }
    let mut changes = Vec::new();
    let mut size = source.len();
    for edit in edits {
        let (span, replacement) = locate(edit)?;
        if source.get(span.clone()).is_none() {
            return Err(conflict(span.start, span.end, "source token"));
        }
        size = size
            .checked_sub(span.len())
            .and_then(|n| n.checked_add(replacement.len()))
            .ok_or_else(|| storage(StorageError::SizeOverflow))?;
        Resident::push(&mut changes, (span, replacement)).map_err(storage)?;
    }
    changes.sort_unstable_by_key(|(span, _)| span.start);
    for pair in changes.windows(2) {
        let (left, right) = (&pair[0].0, &pair[1].0);
        if left.contains(&right.start) || left.start == right.start {
            return Err(conflict(left.start, right.start, "disjoint edits"));
        }
    }
    if size as u64 > maximum {
        return Err(ModelError::mismatch(
            &ModelPath::root(),
            "bounded source bytes",
        ));
    }
    let mut output = String::new();
    Memory::new(&mut Resident)
        .reserve_string(&mut output, size)
        .map_err(storage)?;
    let mut previous = 0;
    for (span, replacement) in changes {
        output.push_str(&source[previous..span.start]);
        output.push_str(&replacement);
        previous = span.end;
    }
    output.push_str(&source[previous..]);
    Ok(Cow::Owned(output))
}
