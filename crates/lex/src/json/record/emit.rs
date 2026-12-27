// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Compact JSON written straight from a record's borrowed members.

use super::{JsonView, ToJson};
use crate::allocation::{CapacityError, CapacitySpace, Memory, Resident, StorageError};
use crate::json::{self, Format, WriteError};

/// Write compact record JSON up to the destination's addressable size.
///
/// # Errors
/// Returns the first storage, size or record nesting refusal from [`write_record`].
pub fn record_string(value: &(impl ToJson + ?Sized)) -> Result<String, StorageError> {
    write_record(value, usize::MAX).map_err(|error| match error {
        WriteError::Storage(cause) => cause,
        WriteError::Bytes { .. } => StorageError::SizeOverflow,
    })
}

/// Write a strict record as compact JSON, keeping the declared member order,
/// optional nulls, arbitrary number lexemes and custom JSON mappings. The
/// byte ceiling applies to the complete UTF-8 output. Borrowed records and
/// sequences may nest up to the default JSON reader depth. A materialized
/// value uses the iterative lexical writer.
///
/// # Errors
/// Returns the first byte limit, depth or storage refusal. No partial document escapes.
pub fn write_record(
    value: &(impl ToJson + ?Sized),
    max_bytes: usize,
) -> Result<String, WriteError> {
    let mut resident = Resident;
    let mut output = Output {
        text: String::new(),
        limit: max_bytes as u64,
        depth: 0,
        memory: Memory::new(&mut resident),
    };
    output.value(value)?;
    Ok(output.text)
}

/// The decimal spelling of `value` in `digits`: at most 39 digits and a sign.
fn decimal(value: i128, digits: &mut [u8; 40]) -> &str {
    let mut magnitude = value.unsigned_abs();
    let mut start = digits.len();
    loop {
        start -= 1;
        // `magnitude % 10` is a single decimal digit, so the conversion holds.
        digits[start] = b'0' + u8::try_from(magnitude % 10).unwrap_or(0);
        magnitude /= 10;
        if magnitude == 0 {
            break;
        }
    }
    if value < 0 {
        start -= 1;
        digits[start] = b'-';
    }
    let spelled = &digits[start..];
    // Only ASCII digits and a sign were written.
    std::str::from_utf8(spelled).unwrap_or_default()
}

struct Output<'a> {
    text: String,
    limit: u64,
    depth: usize,
    memory: Memory<'a, Resident>,
}

impl Output<'_> {
    fn append(&mut self, text: &str) -> Result<(), WriteError> {
        json::append_fragment(&mut self.text, text, Some(self.limit), &mut self.memory)
    }

    fn quoted(&mut self, text: &str) -> Result<(), WriteError> {
        json::append_string(
            &mut self.text,
            text,
            Format::COMPACT.escapes,
            Some(self.limit),
            &mut self.memory,
        )
    }

    fn value(&mut self, value: &(impl ToJson + ?Sized)) -> Result<(), WriteError> {
        let mut result = None;
        value.visit_json(&mut |view| {
            let outcome = match result {
                None => {
                    let compound = matches!(view, JsonView::Record(_) | JsonView::Sequence(_));
                    if compound {
                        self.depth += 1;
                    }
                    let result = if self.depth > json::Limits::DEFAULT.max_depth {
                        Err(WriteError::Storage(StorageError::Capacity(
                            CapacityError::new(
                                CapacitySpace::JsonRecordDepth,
                                self.depth as u128,
                                json::Limits::DEFAULT.max_depth as u128,
                            ),
                        )))
                    } else {
                        self.write(view)
                    };
                    if compound {
                        self.depth -= 1;
                    }
                    result
                }
                // A mapping presents exactly one value; a second is a broken mapping.
                Some(Ok(())) => Err(WriteError::Storage(StorageError::FormattingFailed)),
                Some(Err(cause)) => Err(cause),
            };
            result = Some(outcome);
            outcome
        })?;
        result.unwrap_or(Err(WriteError::Storage(StorageError::FormattingFailed)))
    }

    fn write(&mut self, view: JsonView<'_, '_>) -> Result<(), WriteError> {
        match view {
            JsonView::Text(text) => self.quoted(text),
            JsonView::Integer(value) => {
                let mut digits = [0; 40];
                self.append(decimal(value, &mut digits))
            }
            JsonView::Value(value) => json::write_into_bounded_with_memory(
                &mut self.text,
                value,
                Format::COMPACT,
                self.limit,
                &mut self.memory,
            ),
            JsonView::Record(fields) => {
                self.append("{")?;
                for (index, (name, field)) in fields.iter().enumerate() {
                    if index != 0 {
                        self.append(",")?;
                    }
                    self.quoted(name)?;
                    self.append(":")?;
                    self.value(*field)?;
                }
                self.append("}")
            }
            JsonView::Sequence(items) => {
                self.append("[")?;
                for (index, item) in items.enumerate() {
                    if index != 0 {
                        self.append(",")?;
                    }
                    self.value(item)?;
                }
                self.append("]")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::decimal;

    /// The integer spelling matches the standard decimal form at both ends of
    /// `i128`, where the magnitude of the minimum does not fit the type.
    #[test]
    fn decimal_spells_the_full_i128_range() {
        for value in [i128::MIN, -1, 0, 7, i128::MAX] {
            let mut digits = [0; 40];
            assert_eq!(decimal(value, &mut digits), value.to_string());
        }
    }
}
