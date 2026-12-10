// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Conformance JSON compatibility at the existing value-tree boundary.

use std::borrow::Cow;

use purrdf_lex::allocation::{Memory, Resident};
use purrdf_lex::json::{
    Object, Value,
    record::{DecodeError, FromJson, Record as LexRecord, ToJson, items_with},
};
use purrdf_model::{
    Compound, Decode, Encode, Event, ModelError, ModelPath, ReadHint, Scalar, ValueReader,
    ValueWriter,
};

use super::{Observation, OutcomeKind, Record};

macro_rules! model_record {
    ($type:ty, $expected:literal, {
        $($field:ident : $presence:ident => $read:path),+ $(,)?
    }) => {
        impl Encode for $type {
            fn encode(
                &self,
                path: &ModelPath<'_>,
                out: &mut dyn ValueWriter,
            ) -> Result<(), ModelError> {
                out.write(path, Event::Begin {
                    kind: Compound::Record,
                    members: Some([$(stringify!($field)),+].len()),
                })?;
                $(
                    let name = stringify!($field);
                    let field = path.field(name);
                    out.write(&field, Event::Field(Cow::Borrowed(name)))?;
                    self.$field.encode(&field, out)?;
                )+
                out.write(path, Event::End)
            }
        }

        impl FromJson for $type {
            fn from_json(value: &Value) -> Result<Self, DecodeError> {
                let mut record = LexRecord::new(value, $expected)?;
                $(let $field = record.$presence(stringify!($field), $read)?;)+
                record.deny_unknown()?;
                Ok(Self { $($field),+ })
            }
        }

        impl ToJson for $type {
            fn to_json(&self) -> Value {
                conformance_value(self)
            }
        }
    };
}

model_record!(Observation, "conformance observation", {
    kind: required_with => OutcomeKind::from_json,
    reason: optional_with => text,
    message: required_with => text,
});

model_record!(Record, "conformance record", {
    case: required_with => text,
    profile: required_with => text,
    surface: required_with => text,
    expected: required_with => Observation::from_json,
    observed: required_with => Observation::from_json,
    passed: required_with => boolean,
    artifacts: required_with => text_list,
});

impl Encode for OutcomeKind {
    fn encode(&self, path: &ModelPath<'_>, out: &mut dyn ValueWriter) -> Result<(), ModelError> {
        self.json_str().encode(path, out)
    }
}

/// Preserve the Lex record's original type, index and member errors before
/// projecting admitted scalar input into the shared typed mapping.
fn text(value: &Value) -> Result<String, DecodeError> {
    let text = value
        .as_str()
        .ok_or_else(|| DecodeError::invalid_type(value, "a string"))?;
    decode_scalar(Scalar::Text(Cow::Borrowed(text)))
}

fn boolean(value: &Value) -> Result<bool, DecodeError> {
    let value = value
        .as_bool()
        .ok_or_else(|| DecodeError::invalid_type(value, "a boolean"))?;
    decode_scalar(Scalar::Bool(value))
}

fn text_list(value: &Value) -> Result<Vec<String>, DecodeError> {
    items_with(value, text)
}

struct OneScalar<'de>(Option<Scalar<'de>>);

impl<'de> ValueReader<'de> for OneScalar<'de> {
    fn read(&mut self, _: &ModelPath<'_>, _: ReadHint) -> Result<Option<Event<'de>>, ModelError> {
        Ok(self.0.take().map(Event::Scalar))
    }
}

fn decode_scalar<'de, T: Decode<'de>>(scalar: Scalar<'de>) -> Result<T, DecodeError> {
    T::decode(&ModelPath::root(), &mut OneScalar(Some(scalar))).map_err(DecodeError::native)
}

enum Frame {
    Record {
        object: Object,
        next_field: Option<String>,
    },
    Sequence(Vec<Value>),
    Present(Option<Value>),
}

struct ValueTree<'memory> {
    frames: Vec<Frame>,
    root: Option<Value>,
    memory: Memory<'memory, Resident>,
}

impl ValueTree<'_> {
    fn put(&mut self, path: &ModelPath<'_>, value: Value) -> Result<(), ModelError> {
        let mismatch = || ModelError::mismatch(path, "one conformance JSON value");
        let storage = |cause| ModelError::storage(path, cause);
        match self.frames.last_mut() {
            Some(Frame::Present(slot)) => {
                if slot.replace(value).is_some() {
                    return Err(mismatch());
                }
            }
            Some(Frame::Sequence(items)) => self.memory.push(items, value).map_err(storage)?,
            Some(Frame::Record { object, next_field }) => {
                let key = next_field.take().ok_or_else(mismatch)?;
                *object = std::mem::take(object)
                    .with_memory(&key, value, &mut self.memory)
                    .map_err(storage)?;
                self.memory.release_string(key).map_err(storage)?;
            }
            None => {
                if self.root.replace(value).is_some() {
                    return Err(mismatch());
                }
            }
        }
        Ok(())
    }
}

impl ValueWriter for ValueTree<'_> {
    fn write(&mut self, path: &ModelPath<'_>, event: Event<'_>) -> Result<(), ModelError> {
        let mismatch = || ModelError::mismatch(path, "conformance JSON value shape");
        let storage = |cause| ModelError::storage(path, cause);
        match event {
            Event::Scalar(Scalar::Text(text)) => {
                let value = match text {
                    Cow::Borrowed(value) => self.memory.string(value).map_err(storage)?,
                    Cow::Owned(value) => value,
                };
                self.put(path, Value::String(value))
            }
            Event::Scalar(Scalar::Bool(value)) => self.put(path, Value::Bool(value)),
            Event::Scalar(Scalar::None) => self.put(path, Value::Null),
            Event::Field(name) => match self.frames.last_mut() {
                Some(Frame::Record { next_field, .. }) if next_field.is_none() => {
                    *next_field = Some(self.memory.string(&name).map_err(storage)?);
                    Ok(())
                }
                _ => Err(mismatch()),
            },
            Event::Begin { kind, .. } => {
                let frame = match kind {
                    Compound::Record => Frame::Record {
                        object: Object::new(),
                        next_field: None,
                    },
                    Compound::Sequence => Frame::Sequence(Vec::new()),
                    Compound::Some => Frame::Present(None),
                    _ => return Err(mismatch()),
                };
                self.memory.push(&mut self.frames, frame).map_err(storage)
            }
            Event::End => {
                let value = match self.frames.pop() {
                    Some(Frame::Record {
                        object,
                        next_field: None,
                    }) => Value::Object(object),
                    Some(Frame::Sequence(items)) => Value::Array(items),
                    Some(Frame::Present(Some(value))) => value,
                    _ => return Err(mismatch()),
                };
                self.put(path, value)
            }
            _ => Err(mismatch()),
        }
    }

    fn finish(&mut self, path: &ModelPath<'_>) -> Result<(), ModelError> {
        if self.root.is_some() && self.frames.is_empty() {
            Ok(())
        } else {
            Err(ModelError::mismatch(
                path,
                "complete conformance JSON value",
            ))
        }
    }
}

fn conformance_value(value: &impl Encode) -> Value {
    let mut resident = Resident;
    let mut tree = ValueTree {
        frames: Vec::new(),
        root: None,
        memory: Memory::new(&mut resident),
    };
    let path = ModelPath::root();
    // ToJson has no failure channel. The conformance mappings emit only complete
    // records, arrays, text, Booleans and optional text. The legacy conversion
    // likewise cannot return a resident allocation refusal.
    value
        .encode(&path, &mut tree)
        .and_then(|()| tree.finish(&path))
        .expect("conformance mapping and resident JSON value storage");
    tree.root
        .expect("the finished JSON value tree has one root")
}
