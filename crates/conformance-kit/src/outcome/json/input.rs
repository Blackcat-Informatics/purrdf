// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::{borrow::Cow, slice};

use purrdf_lex::allocation::{Memory, Resident};
use purrdf_lex::json::{
    Value,
    record::{DecodeError, FromJson as _, JsonKey, Record, Within},
};
use purrdf_model::{
    Compound, Decode, Describe, Description, DescriptionFn, Event, FieldDescription, ModelError,
    ModelPath, PathSegment, ReadHint, RecordMember, Scalar, Shape, ValueReader,
};

use super::OutcomeKind;

/// Decode one already parsed tree in model declaration order. Native record
/// selection retains duplicate, missing and unknown member precedence.
pub(super) fn decode<'de, T: Decode<'de> + Describe>(value: &'de Value) -> Result<T, DecodeError> {
    let mut resident = Resident;
    let mut reader = Projection {
        pending: Some((value, T::describe())),
        frames: Vec::new(),
        memory: Memory::new(&mut resident),
        failure: None,
    };
    match T::decode(&ModelPath::root(), &mut reader) {
        Ok(value) => Ok(value),
        Err(error) => {
            let Some(mut cause) = reader.failure else {
                return Err(DecodeError::native(error));
            };
            let path = error.path().map_err(DecodeError::from_storage)?;
            for segment in path.iter().rev() {
                cause = match segment {
                    PathSegment::Field(name) => cause.within(name),
                    PathSegment::Key(key) => cause.within(key),
                    PathSegment::Index(index) => cause.within_index_native(*index, None),
                    _ => return Err(DecodeError::native(error)),
                };
            }
            Err(cause)
        }
    }
}

fn record_label(name: Option<&str>) -> Result<&'static str, DecodeError> {
    match name {
        Some("Record") => Ok("conformance record"),
        Some("Observation") => Ok("conformance observation"),
        Some("Input") => Ok("inventory input"),
        Some("ServiceInput") => Ok("inventory service input"),
        Some("ExpectedSpec") => Ok("inventory expected outcome"),
        Some("Suite") => Ok("catalog suite"),
        Some("Artifact") => Ok("reviewed artifact"),
        Some("Case") => Ok("independent case review"),
        Some("Index") => Ok("independent review registry"),
        _ => Err(DecodeError::custom("a conformance JSON record")),
    }
}

enum Members {
    Plain(slice::Iter<'static, FieldDescription>),
    Mapped(slice::Iter<'static, RecordMember>),
}

impl Members {
    fn next(&mut self) -> Result<Option<(FieldDescription, bool)>, DecodeError> {
        match self {
            Self::Plain(fields) => Ok(fields.next().map(|field| (*field, true))),
            Self::Mapped(fields) => match fields.next() {
                Some(RecordMember::Field {
                    description,
                    aliases: [],
                    required,
                }) => Ok(Some((*description, *required))),
                None => Ok(None),
                Some(_) => Err(DecodeError::custom("a declared conformance JSON member")),
            },
        }
    }
}

enum Frame<'de> {
    Record(Record<'de>, Members),
    Sequence(slice::Iter<'de, Value>, DescriptionFn),
    Present,
}

struct Projection<'input, 'memory> {
    pending: Option<(&'input Value, Description)>,
    frames: Vec<Frame<'input>>,
    memory: Memory<'memory, Resident>,
    failure: Option<DecodeError>,
}

impl<'de> Projection<'de, '_> {
    fn push(&mut self, frame: Frame<'de>) -> Result<(), DecodeError> {
        self.memory
            .push(&mut self.frames, frame)
            .map_err(DecodeError::from_storage)
    }

    fn open(
        &mut self,
        value: &'de Value,
        description: Description,
    ) -> Result<Event<'de>, DecodeError> {
        let kind = match description.shape {
            Shape::Option(member) => {
                if matches!(value, Value::Null) {
                    return Ok(Event::Scalar(Scalar::None));
                }
                self.push(Frame::Present)?;
                self.pending = Some((value, member()));
                return Ok(Event::Begin {
                    kind: Compound::Some,
                    members: Some(1),
                });
            }
            Shape::Record(fields) => {
                let record = Record::new(value, record_label(description.name)?)?;
                self.push(Frame::Record(record, Members::Plain(fields.iter())))?;
                Compound::Record
            }
            Shape::MappedRecord(fields) => {
                let record = Record::new(value, record_label(description.name)?)?;
                self.push(Frame::Record(record, Members::Mapped(fields.iter())))?;
                Compound::Record
            }
            Shape::Sequence(member) => {
                let items = value
                    .as_array()
                    .ok_or_else(|| DecodeError::invalid_type(value, "a sequence"))?;
                self.push(Frame::Sequence(items.iter(), member))?;
                return Ok(Event::Begin {
                    kind: Compound::Sequence,
                    members: Some(items.len()),
                });
            }
            Shape::Text if description.name == Some("OutcomeKind") => {
                // Preserve the Lex vocabulary's original native refusal and wording.
                let text = value
                    .as_str()
                    .ok_or_else(|| DecodeError::invalid_type(value, "enum OutcomeKind"))?;
                OutcomeKind::from_key(text)?;
                return Ok(Event::Scalar(Scalar::Text(Cow::Borrowed(text))));
            }
            Shape::Text => {
                let text = value
                    .as_str()
                    .ok_or_else(|| DecodeError::invalid_type(value, "a string"))?;
                return Ok(Event::Scalar(Scalar::Text(Cow::Borrowed(text))));
            }
            // The registry revision is u32 and the suite count is usize.
            // Lex keeps the destination's name and the native pointer width.
            Shape::Unsigned(32) => {
                return Ok(Event::Scalar(Scalar::Unsigned(
                    u32::from_json(value)?.into(),
                )));
            }
            Shape::Unsigned(64) => {
                return Ok(Event::Scalar(Scalar::Unsigned(
                    usize::from_json(value)? as u128
                )));
            }
            Shape::Bool => {
                let boolean = value
                    .as_bool()
                    .ok_or_else(|| DecodeError::invalid_type(value, "a boolean"))?;
                return Ok(Event::Scalar(Scalar::Bool(boolean)));
            }
            _ => return Err(DecodeError::custom("a conformance JSON value")),
        };
        Ok(Event::Begin {
            kind,
            members: None,
        })
    }

    fn next(&mut self) -> Result<Option<Event<'de>>, DecodeError> {
        if let Some((value, description)) = self.pending.take() {
            return self.open(value, description).map(Some);
        }
        match self.frames.last_mut() {
            None => return Ok(None),
            Some(Frame::Record(record, fields)) => {
                while let Some((field, required)) = fields.next()? {
                    let value = if required {
                        Some(record.required_with(field.name, Ok::<_, DecodeError>)?)
                    } else {
                        record.optional_with(field.name, Ok::<_, DecodeError>)?
                    };
                    if let Some(value) = value {
                        self.pending = Some((value, (field.value)()));
                        return Ok(Some(Event::Field(Cow::Borrowed(field.name))));
                    }
                }
            }
            Some(Frame::Sequence(values, describe)) => {
                let member = describe();
                if let Some(value) = values.next() {
                    return self.open(value, member).map(Some);
                }
            }
            Some(Frame::Present) => {}
        }
        if let Some(Frame::Record(record, _)) = self.frames.pop() {
            record.deny_unknown()?;
        }
        Ok(Some(Event::End))
    }
}

impl<'de> ValueReader<'de> for Projection<'de, '_> {
    fn read(
        &mut self,
        path: &ModelPath<'_>,
        _: ReadHint,
    ) -> Result<Option<Event<'de>>, ModelError> {
        self.next().map_err(|failure| {
            self.failure = Some(failure);
            ModelError::mismatch(path, "declared conformance JSON value")
        })
    }
}
