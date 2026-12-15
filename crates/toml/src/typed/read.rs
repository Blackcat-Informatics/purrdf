// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::borrow::Cow;

use purrdf_lex::allocation::{Ceiling, Memory};
use purrdf_model::{
    Compound, DocumentStorage, Event, ExternalEnumReader, ModelError, ModelPath, ReadHint,
    Scalar as EventScalar, Shape, TemporalKind, ValueReader,
};

use super::Account;
use crate::{Float, Kind, Node, Scalar};

/// A model event reader backed by the validated TOML arena.
///
/// Enums use the external representation of [`ExternalEnumReader`].
#[derive(Debug)]
pub struct Reader {
    events: ExternalEnumReader<Arena>,
}

impl Reader {
    pub(super) fn new(nodes: Vec<Node>, max_model_bytes: u64) -> Self {
        Self {
            events: ExternalEnumReader::new(Arena::new(nodes, max_model_bytes)),
        }
    }
}

impl<'de> ValueReader<'de> for Reader {
    fn read(
        &mut self,
        path: &ModelPath<'_>,
        hint: ReadHint,
    ) -> Result<Option<Event<'de>>, ModelError> {
        self.events.read(path, hint)
    }
}

#[derive(Debug)]
struct Arena {
    nodes: Vec<Node>,
    stack: Vec<Frame>,
    account: Account,
    started: bool,
}

#[derive(Clone, Copy, Debug)]
enum Mode {
    Record,
    Map,
    Sequence,
    Wrapped,
}

#[derive(Clone, Copy, Debug)]
struct Frame {
    node: usize,
    next: usize,
    mode: Mode,
    has_key: bool,
}

impl DocumentStorage for Arena {
    type Admission = Ceiling;

    fn document_memory<T, E>(
        &mut self,
        body: impl FnOnce(&mut Memory<'_, Ceiling>) -> Result<T, E>,
    ) -> Result<T, E> {
        self.account.memory(body)
    }
}

impl Arena {
    fn new(nodes: Vec<Node>, max_model_bytes: u64) -> Self {
        Self {
            nodes,
            account: Account::new(max_model_bytes),
            stack: Vec::new(),
            started: false,
        }
    }

    fn begin<'de>(
        &mut self,
        path: &ModelPath<'_>,
        node: usize,
        mode: Mode,
        kind: Compound<'de>,
        members: usize,
    ) -> Result<Event<'de>, ModelError> {
        // The parser already checked physical nesting. Model wrappers add
        // traversal state, not TOML nesting, and share this stack's byte ceiling.
        self.account.admit(path, |memory| {
            memory.push(
                &mut self.stack,
                Frame {
                    node,
                    mode,
                    next: 0,
                    has_key: false,
                },
            )
        })?;
        Ok(Event::Begin {
            kind,
            members: Some(members),
        })
    }

    fn value<'de>(
        &mut self,
        path: &ModelPath<'_>,
        node: usize,
        hint: ReadHint,
    ) -> Result<Event<'de>, ModelError> {
        let shape = match hint {
            ReadHint::Value(shape) => Some(shape),
            ReadHint::Any => None,
            _ => return Err(ModelError::mismatch(path, "TOML value")),
        };
        if let Some(shape) = shape {
            let wrapper = match shape {
                Shape::Option(_) => Some(Compound::Some),
                Shape::Newtype(_) | Shape::MappedNewtype(_) => Some(Compound::Newtype),
                _ => None,
            };
            if let Some(wrapper) = wrapper {
                return self.begin(path, node, Mode::Wrapped, wrapper, 1);
            }
        }
        let item = &mut self.nodes[node];
        let members = item.children.len();
        match &mut item.kind {
            Kind::Scalar(scalar) => read_scalar(scalar, shape, path).map(Event::Scalar),
            Kind::Table(_) if matches!(shape, Some(Shape::Map { .. })) => {
                self.begin(path, node, Mode::Map, Compound::Map, members)
            }
            Kind::Table(_) => self.begin(path, node, Mode::Record, Compound::Record, members),
            Kind::Array | Kind::ArrayOfTables => {
                let kind = if matches!(shape, Some(Shape::Tuple(_) | Shape::MappedTuple(_))) {
                    Compound::Tuple
                } else {
                    Compound::Sequence
                };
                self.begin(path, node, Mode::Sequence, kind, members)
            }
        }
    }
}

impl<'de> ValueReader<'de> for Arena {
    fn read(
        &mut self,
        path: &ModelPath<'_>,
        hint: ReadHint,
    ) -> Result<Option<Event<'de>>, ModelError> {
        let Some(frame) = self.stack.last_mut() else {
            if self.started {
                return Ok(None);
            }
            self.started = true;
            return self.value(path, 0, hint).map(Some);
        };
        if matches!(frame.mode, Mode::Wrapped) && frame.next == 0 {
            frame.next = 1;
            let node = frame.node;
            return self.value(path, node, hint).map(Some);
        }
        let Some(&child) = self.nodes[frame.node]
            .children
            .get(frame.next)
            .filter(|_| !matches!(frame.mode, Mode::Wrapped))
        else {
            self.stack.pop();
            return Ok(Some(Event::End));
        };
        if !frame.has_key && matches!(frame.mode, Mode::Record | Mode::Map) {
            let key = self.nodes[child]
                .key
                .as_mut()
                .ok_or_else(|| ModelError::mismatch(path, "named TOML member"))?;
            frame.has_key = true;
            let key = std::mem::take(&mut key.decoded);
            let event = match frame.mode {
                Mode::Record => Event::Field(Cow::Owned(key)),
                _ => Event::Scalar(read_text(key, hint, path)?),
            };
            return Ok(Some(event));
        }
        frame.has_key = false;
        frame.next += 1;
        self.value(path, child, hint).map(Some)
    }
}

fn read_text<'de>(
    text: String,
    hint: ReadHint,
    path: &ModelPath<'_>,
) -> Result<EventScalar<'de>, ModelError> {
    if matches!(hint, ReadHint::Value(Shape::Char)) {
        let mut chars = text.chars();
        return match (chars.next(), chars.next()) {
            (Some(value), None) => Ok(EventScalar::Char(value)),
            _ => Err(ModelError::mismatch(path, "one Unicode scalar")),
        };
    }
    Ok(EventScalar::Text(Cow::Owned(text)))
}

fn read_scalar<'de>(
    scalar: &mut Scalar,
    shape: Option<Shape>,
    path: &ModelPath<'_>,
) -> Result<EventScalar<'de>, ModelError> {
    Ok(match scalar {
        Scalar::String(value) => {
            return read_text(
                std::mem::take(value),
                shape.map_or(ReadHint::Any, ReadHint::Value),
                path,
            );
        }
        Scalar::Boolean(value) => EventScalar::Bool(*value),
        Scalar::Integer(value) if matches!(shape, Some(Shape::Unsigned(_))) => {
            EventScalar::Unsigned(
                u128::try_from(*value)
                    .map_err(|_| ModelError::mismatch(path, "nonnegative TOML integer"))?,
            )
        }
        Scalar::Integer(value) => EventScalar::Signed(i128::from(*value)),
        Scalar::Float(value) => read_float(*value, shape, path)?,
        Scalar::OffsetDateTime(text) => read_time(TemporalKind::OffsetDateTime, text),
        Scalar::LocalDateTime(text) => read_time(TemporalKind::LocalDateTime, text),
        Scalar::LocalDate(text) => read_time(TemporalKind::LocalDate, text),
        Scalar::LocalTime(text) => read_time(TemporalKind::LocalTime, text),
    })
}

fn read_time<'de>(kind: TemporalKind, text: &mut String) -> EventScalar<'de> {
    EventScalar::Temporal {
        kind,
        text: Cow::Owned(std::mem::take(text)),
    }
}

fn read_float<'de>(
    value: Float,
    shape: Option<Shape>,
    path: &ModelPath<'_>,
) -> Result<EventScalar<'de>, ModelError> {
    let value = match value {
        Float::Finite(value) => value,
        Float::Infinity { negative: false } => f64::INFINITY,
        Float::Infinity { negative: true } => f64::NEG_INFINITY,
        Float::Nan { negative: false } => f64::NAN,
        Float::Nan { negative: true } => -f64::NAN,
    };
    if matches!(shape, Some(Shape::Float32)) {
        let narrow = value as f32;
        if value.is_finite() && !narrow.is_finite() {
            return Err(ModelError::mismatch(path, "single-precision TOML float"));
        }
        let narrow = if value.is_nan() {
            f32::NAN.copysign(if value.is_sign_negative() { -1.0 } else { 1.0 })
        } else {
            narrow
        };
        Ok(EventScalar::Float32(narrow))
    } else {
        Ok(EventScalar::Float64(value))
    }
}
