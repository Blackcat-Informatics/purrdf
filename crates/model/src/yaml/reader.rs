// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::borrow::Cow;

use purrdf_lex::{
    allocation::{Ceiling, Memory},
    json::Number,
    yaml as lex,
};

use crate::{
    Compound, DocumentStorage, Event, ModelError, ModelPath, ReadHint, Scalar, Shape, ValueReader,
};

use super::key::{Keys, Refusal};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Value,
    MapKey,
    Field,
}

#[derive(Clone, Copy)]
struct Item {
    id: lex::NodeId,
    role: Role,
    alias_at: Option<usize>,
}

#[derive(Clone, Copy)]
struct Location {
    end: usize,
    alias_at: Option<usize>,
}

enum Frame<'arena> {
    Sequence {
        items: &'arena [lex::NodeId],
        next: usize,
        location: Location,
    },
    Map {
        entries: &'arena [lex::SyntaxEntry],
        next: usize,
        value_next: bool,
        key_role: Role,
        keys: Keys,
        location: Location,
    },
    Wrapper(usize),
}

enum Step {
    Node(Item),
    End(usize),
    Finished,
}

pub(super) struct Reader<'arena, 'input, 'values> {
    syntax: &'arena lex::SyntaxStream<'input>,
    core: &'values mut lex::CoreScalars<'arena, 'input>,
    pending: Option<Item>,
    frames: Vec<Frame<'arena>>,
    pub(super) at: usize,
}

impl DocumentStorage for Reader<'_, '_, '_> {
    type Admission = Ceiling;

    fn document_memory<T, E>(
        &mut self,
        body: impl FnOnce(&mut Memory<'_, Ceiling>) -> Result<T, E>,
    ) -> Result<T, E> {
        self.core.with_memory(body)
    }
}

impl<'arena, 'input, 'values> Reader<'arena, 'input, 'values> {
    pub(super) fn new(
        syntax: &'arena lex::SyntaxStream<'input>,
        core: &'values mut lex::CoreScalars<'arena, 'input>,
        root: lex::NodeId,
    ) -> Self {
        Self {
            syntax,
            core,
            pending: Some(Item {
                id: root,
                role: Role::Value,
                alias_at: None,
            }),
            frames: Vec::new(),
            at: syntax.node(root).map_or(0, |node| node.span.start),
        }
    }

    fn next(&mut self, path: &ModelPath<'_>) -> Result<Step, ModelError> {
        if let Some(item) = self.pending.take() {
            return Ok(Step::Node(item));
        }
        let end = match self.frames.last_mut() {
            Some(Frame::Sequence {
                items,
                next,
                location,
            }) => {
                if let Some(&id) = items.get(*next) {
                    *next += 1;
                    return Ok(Step::Node(Item {
                        id,
                        role: Role::Value,
                        alias_at: location.alias_at,
                    }));
                }
                location.end
            }
            Some(Frame::Map {
                entries,
                next,
                value_next,
                key_role,
                location,
                ..
            }) => {
                if let Some(entry) = entries.get(*next) {
                    let (id, role) = if *value_next {
                        *next += 1;
                        (entry.value, Role::Value)
                    } else {
                        (entry.key, *key_role)
                    };
                    *value_next = !*value_next;
                    return Ok(Step::Node(Item {
                        id,
                        role,
                        alias_at: location.alias_at,
                    }));
                }
                location.end
            }
            Some(Frame::Wrapper(at)) => *at,
            None => return Ok(Step::Finished),
        };
        if let Some(Frame::Map { keys, .. }) = self.frames.pop() {
            self.core
                .with_memory(|memory| keys.release(memory))
                .map_err(|cause| ModelError::storage(path, cause))?;
        }
        Ok(Step::End(end))
    }

    fn push(&mut self, path: &ModelPath<'_>, frame: Frame<'arena>) -> Result<(), ModelError> {
        self.core
            .with_memory(|memory| memory.push(&mut self.frames, frame))
            .map_err(|cause| ModelError::storage(path, cause))
    }

    pub(super) fn release(&mut self, path: &ModelPath<'_>) -> Result<(), ModelError> {
        let frames = std::mem::take(&mut self.frames);
        self.core
            .with_memory(|memory| memory.release_vec(frames))
            .map_err(|cause| ModelError::storage(path, cause))
    }

    fn text(
        &mut self,
        path: &ModelPath<'_>,
        scalar: &lex::SyntaxScalar,
    ) -> Result<Cow<'input, str>, ModelError> {
        if let Some(raw) = self.syntax.raw(scalar.raw) {
            if raw == scalar.text {
                return Ok(Cow::Borrowed(raw));
            }
            // Borrow an unescaped quoted payload only when it equals the
            // parser's normalized scalar byte for byte.
            if let [quote @ (b'"' | b'\''), .., end] = raw.as_bytes()
                && quote == end
                && raw[1..raw.len() - 1] == scalar.text
            {
                return Ok(Cow::Borrowed(&raw[1..raw.len() - 1]));
            }
        }
        self.core
            .copy_text(&scalar.text, self.at)
            .map(Cow::Owned)
            .map_err(|error| ModelError::malformed(path, "YAML text", error))
    }

    fn node(
        &mut self,
        path: &ModelPath<'_>,
        mut item: Item,
        hint: ReadHint,
    ) -> Result<Event<'input>, ModelError> {
        let syntax = self.syntax;
        let occurrence = syntax
            .node(item.id)
            .ok_or_else(|| ModelError::mismatch(path, "admitted YAML occurrence"))?;
        let resolved = if matches!(occurrence.kind, lex::NodeKind::Alias { .. }) {
            item.alias_at = item.alias_at.or(Some(occurrence.span.start));
            syntax
                .resolve_alias(item.id)
                .and_then(|id| syntax.node(id))
                .ok_or_else(|| ModelError::mismatch(path, "admitted YAML alias target"))?
        } else {
            occurrence
        };
        self.at = item.alias_at.unwrap_or(occurrence.span.start);
        let shape = match hint {
            ReadHint::Value(shape) => Some(shape),
            _ => None,
        };
        let native = self
            .core
            .resolve(item.id)
            .map_err(|error| ModelError::malformed(path, "YAML Core node", error))?;
        if matches!(shape, Some(Shape::Temporal(_))) {
            return Err(ModelError::mismatch(path, "non-temporal YAML Core scalar"));
        }
        if item.role == Role::Value {
            let wrapper = match shape {
                Some(Shape::Option(_)) if !matches!(native, Some(lex::CoreScalar::Null)) => {
                    Some(Compound::Some)
                }
                Some(Shape::Newtype(_) | Shape::MappedNewtype(_)) => Some(Compound::Newtype),
                _ => None,
            };
            if let Some(kind) = wrapper {
                self.push(path, Frame::Wrapper(self.at))?;
                self.pending = Some(item);
                return Ok(Event::Begin {
                    kind,
                    members: Some(1),
                });
            }
        }
        let Some(native) = native else {
            if item.role != Role::Value {
                return Err(ModelError::malformed(
                    path,
                    "scalar YAML key",
                    Refusal::CollectionKey,
                ));
            }
            let location = Location {
                end: item.alias_at.unwrap_or(resolved.span.end),
                alias_at: item.alias_at,
            };
            let (frame, kind, count) = match &resolved.kind {
                lex::NodeKind::Sequence { items, .. } => (
                    Frame::Sequence {
                        items,
                        next: 0,
                        location,
                    },
                    if matches!(shape, Some(Shape::Tuple(_) | Shape::MappedTuple(_))) {
                        Compound::Tuple
                    } else {
                        Compound::Sequence
                    },
                    items.len(),
                ),
                lex::NodeKind::Mapping { entries, .. } => {
                    let typed = matches!(shape, Some(Shape::Map { .. }));
                    (
                        Frame::Map {
                            entries,
                            next: 0,
                            value_next: false,
                            location,
                            key_role: if typed { Role::MapKey } else { Role::Field },
                            keys: Keys::default(),
                        },
                        if typed {
                            Compound::Map
                        } else {
                            Compound::Record
                        },
                        entries.len(),
                    )
                }
                _ => return Err(ModelError::mismatch(path, "YAML collection")),
            };
            self.push(path, frame)?;
            return Ok(Event::Begin {
                kind,
                members: Some(count),
            });
        };
        let scalar = match native {
            lex::CoreScalar::Null => {
                if matches!(shape, Some(Shape::Option(_))) {
                    Scalar::None
                } else {
                    Scalar::Unit
                }
            }
            lex::CoreScalar::Bool(value) => Scalar::Bool(value),
            lex::CoreScalar::Number(value) => number(path, shape, value)?,
            lex::CoreScalar::Text(_) => {
                let lex::NodeKind::Scalar(scalar) = &resolved.kind else {
                    return Err(ModelError::mismatch(path, "YAML text scalar"));
                };
                if item.role != Role::Field && matches!(shape, Some(Shape::Char)) {
                    let mut chars = scalar.text.chars();
                    match (chars.next(), chars.next()) {
                        (Some(ch), None) => Scalar::Char(ch),
                        _ => return Err(ModelError::mismatch(path, "one YAML Unicode scalar")),
                    }
                } else {
                    Scalar::Text(self.text(path, scalar)?)
                }
            }
        };
        match item.role {
            Role::Value => Ok(Event::Scalar(scalar)),
            Role::MapKey => {
                let Some(Frame::Map { keys, .. }) = self.frames.last_mut() else {
                    return Err(ModelError::mismatch(path, "YAML map key position"));
                };
                self.core
                    .with_memory(|memory| keys.remember(path, &scalar, self.at, memory))?;
                Ok(Event::Scalar(scalar))
            }
            Role::Field => {
                let Scalar::Text(text) = scalar else {
                    return Err(ModelError::mismatch(path, "YAML text field name"));
                };
                let field_path = path.key(&text);
                let Some(Frame::Map { keys, .. }) = self.frames.last_mut() else {
                    return Err(ModelError::mismatch(path, "YAML record field position"));
                };
                self.core
                    .with_memory(|memory| keys.field(&field_path, &text, self.at, memory))?;
                Ok(Event::Field(text))
            }
        }
    }
}

impl<'input> ValueReader<'input> for Reader<'_, 'input, '_> {
    fn read(
        &mut self,
        path: &ModelPath<'_>,
        hint: ReadHint,
    ) -> Result<Option<Event<'input>>, ModelError> {
        match self.next(path)? {
            Step::Node(item) => self.node(path, item, hint).map(Some),
            Step::End(at) => {
                self.at = at;
                Ok(Some(Event::End))
            }
            Step::Finished => Ok(None),
        }
    }
}

fn number(
    path: &ModelPath<'_>,
    shape: Option<Shape>,
    value: &Number,
) -> Result<Scalar<'static>, ModelError> {
    let scalar = match shape {
        Some(Shape::Signed(_)) => value.as_i128().map(Scalar::Signed),
        Some(Shape::Unsigned(_)) => value.lexeme().parse::<u128>().ok().map(Scalar::Unsigned),
        Some(Shape::Float32) => value
            .lexeme()
            .parse::<f32>()
            .ok()
            .filter(|value| value.is_finite())
            .map(Scalar::Float32),
        Some(Shape::Float64) => {
            let value = value.as_f64();
            value.is_finite().then_some(Scalar::Float64(value))
        }
        _ if value.is_integer() => value
            .as_i128()
            .map(Scalar::Signed)
            .or_else(|| value.lexeme().parse::<u128>().ok().map(Scalar::Unsigned)),
        _ => {
            let value = value.as_f64();
            value.is_finite().then_some(Scalar::Float64(value))
        }
    };
    scalar.ok_or_else(|| ModelError::malformed(path, "representable YAML number", Refusal::Number))
}
