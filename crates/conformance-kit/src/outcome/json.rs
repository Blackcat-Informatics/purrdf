// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Conformance JSON compatibility at the existing value-tree boundary.

use std::borrow::Cow;

use purrdf_lex::allocation::{Memory, Resident};
use purrdf_lex::json::{
    Object, Value,
    record::{DecodeError, FromJson, IntoJsonNative as _, JsonKey, ToJson},
};
use purrdf_model::{
    Compound, Decode, Describe, Description, Encode, Event, ModelError, ModelPath, ReadHint,
    Scalar, Shape, ValueReader, ValueWriter,
};

use super::{Observation, OutcomeKind, Record};

mod input;

macro_rules! model_record {
    ($($type:ty),+ $(,)?) => {$(
        impl FromJson for $type {
            fn from_json(value: &Value) -> Result<Self, DecodeError> {
                input::decode(value)
            }
        }

        impl ToJson for $type {
            fn to_json(&self) -> Value {
                conformance_value(self)
            }
        }
    )+};
}

model_record!(
    Observation,
    Record,
    crate::inventory::Input,
    crate::inventory::ServiceInput,
    crate::inventory::ExpectedSpec,
    crate::inventory::Suite,
    crate::reviews::Artifact,
    crate::reviews::Case,
    crate::reviews::Index,
);

impl Describe for OutcomeKind {
    fn describe() -> Description {
        Description {
            name: Some("OutcomeKind"),
            shape: Shape::Text,
        }
    }
}

impl<'de> Decode<'de> for OutcomeKind {
    fn decode(path: &ModelPath<'_>, reader: &mut dyn ValueReader<'de>) -> Result<Self, ModelError> {
        let Some(Event::Scalar(Scalar::Text(text))) =
            reader.read(path, ReadHint::Value(Shape::Text))?
        else {
            return Err(ModelError::mismatch(path, "conformance outcome"));
        };
        Self::from_key(&text)
            .map_err(|cause| ModelError::malformed(path, "conformance outcome", cause))
    }
}

impl Encode for OutcomeKind {
    fn encode(&self, path: &ModelPath<'_>, out: &mut dyn ValueWriter) -> Result<(), ModelError> {
        self.json_str().encode(path, out)
    }
}

enum Frame {
    Record {
        object: Object,
        next_field: Option<Cow<'static, str>>,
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
                if let Cow::Owned(key) = key {
                    self.memory.release_string(key).map_err(storage)?;
                }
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
            Event::Scalar(Scalar::Unsigned(value)) => {
                let number = value.into_json_native(&mut self.memory).map_err(storage)?;
                self.put(path, number)
            }
            Event::Scalar(Scalar::Bool(value)) => self.put(path, Value::Bool(value)),
            Event::Scalar(Scalar::None) => self.put(path, Value::Null),
            Event::Field(name) => match self.frames.last_mut() {
                Some(Frame::Record { next_field, .. }) if next_field.is_none() => {
                    *next_field = Some(match path.field_name(&name) {
                        Some(key) => Cow::Borrowed(key),
                        None => Cow::Owned(self.memory.string(&name).map_err(storage)?),
                    });
                    Ok(())
                }
                _ => Err(mismatch()),
            },
            Event::Begin { kind, members } => {
                let frame = match kind {
                    Compound::Record => Frame::Record {
                        object: Object::new(),
                        next_field: None,
                    },
                    Compound::Sequence => {
                        let mut items = Vec::new();
                        self.memory
                            .reserve(&mut items, members.unwrap_or(0))
                            .map_err(storage)?;
                        Frame::Sequence(items)
                    }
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
    // records, arrays, optional values, unsigned integers, text and Booleans. The legacy conversion
    // likewise cannot return a resident allocation refusal.
    value
        .encode(&path, &mut tree)
        .and_then(|()| tree.finish(&path))
        .expect("conformance mapping and resident JSON value storage");
    tree.root
        .expect("the finished JSON value tree has one root")
}
