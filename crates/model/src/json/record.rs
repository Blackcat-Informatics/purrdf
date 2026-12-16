// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use purrdf_lex::allocation::{CapacityError, CapacitySpace, Memory, Resident, StorageError};
use purrdf_lex::json::{
    self, Format, WriteError,
    record::{DecodeError, JsonView, Member, Record, ToJson},
};

/// Declare a closed JSON record using the strict Lex field and constructor
/// rules. Index input once, then check fields in declaration order. A repeated
/// key is reported when that field is read. Unknown keys come last.
///
/// ```
/// struct Row { id: u64, label: Option<String> }
/// purrdf_model::json_record!(Row as "row" {
///     "id" => id: required,
///     "label" => label: optional,
/// });
/// ```
#[macro_export]
macro_rules! json_record {
    ($($fields:tt)*) => {
        $crate::json::lex_record!(@index $crate::json::index, $($fields)*);
    };
}

/// Read an internal discriminant before selecting the payload fields.
/// The returned reader already accounts for the tag when checking for
/// undeclared members. Call `deny_unknown` for closed variants.
///
/// # Errors
/// Returns the original object, missing field, duplicate or variant refusal.
pub fn tagged<'a>(
    value: &'a json::Value,
    label: &str,
    discriminator: &'static str,
    variants: &[&str],
) -> Result<(&'a str, Record<'a>), DecodeError> {
    let mut record = Record::new(value, label)?;
    let tag = record.tag(discriminator, variants)?;
    Ok((tag, record))
}

/// A borrowed JSON object indexed by the declared names of a model.
#[derive(Debug)]
pub struct Index<'a, const N: usize> {
    value: &'a json::Value,
    label: &'static str,
    names: &'static [&'static str; N],
    slots: [Member<'a>; N],
    unknown: Option<(&'a str, &'a json::Value)>,
}

impl<const N: usize> Index<'_, N> {
    /// Start a strict record reader. Request each declared name once in order.
    /// Call `deny_unknown` after the last field to close the record.
    ///
    /// # Errors
    /// Returns a lexical type refusal if the input is not an object.
    pub fn reader(&self) -> Result<Record<'_>, DecodeError> {
        Record::indexed(
            self.value,
            self.label,
            self.names,
            &self.slots,
            self.unknown,
        )
    }
}

/// Index one object using distinct static names in declaration order.
/// Repeated and undeclared names retain their place in refusal order.
///
/// # Errors
/// Returns the strict record refusal if the input is not an object.
pub fn index<'a, const N: usize>(
    value: &'a json::Value,
    label: &'static str,
    names: &'static [&'static str; N],
) -> Result<Index<'a, N>, DecodeError> {
    let json::Value::Object(object) = value else {
        return Err(DecodeError::invalid_type(value, label));
    };
    let mut slots = [Member::Absent; N];
    let mut unknown = None;
    for (ordinal, (key, member)) in object.iter().enumerate() {
        // A document produced by this declaration visits each name once.
        let index = if names.get(ordinal).is_some_and(|name| *name == key) {
            ordinal
        } else if let Some(index) = names.iter().position(|name| *name == key) {
            index
        } else {
            unknown.get_or_insert((key.as_str(), member));
            continue;
        };
        slots[index] = match slots[index] {
            Member::Absent => Member::Present(member),
            Member::Present(_) | Member::Duplicate => Member::Duplicate,
        };
    }
    Ok(Index {
        value,
        label,
        names,
        slots,
        unknown,
    })
}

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

/// Write a strict Lex record as compact JSON, keeping the declared member
/// order, optional nulls, arbitrary number lexemes and custom JSON mappings.
/// The byte ceiling applies to the complete UTF-8 output. Borrowed records
/// and sequences may nest up to the default JSON reader depth. A materialized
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
                // Decimal i128 occupies at most 40 ASCII bytes including the sign.
                let bytes =
                    crate::codec::number_bytes(&crate::ModelPath::root(), &mut digits, value)
                        .expect("an i128 fits in 40 decimal bytes including its sign");
                self.append(std::str::from_utf8(bytes).expect("decimal digits and sign are ASCII"))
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
