// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use purrdf_lex::allocation::{Ceiling, Memory};
use purrdf_model::{
    Compound, DocumentStorage, Event, ExternalEnumWriter, ModelError, ModelPath,
    Scalar as EventScalar, Sink, ValueWriter,
};
use std::borrow::Cow;

use super::{Account, temporal};
use crate::{Bounds, Float, Scalar, cost};

mod emit;

/// A fresh TOML model writer. The destination is written on completion.
///
/// Enums use the external representation of [`ExternalEnumWriter`]: a unit
/// variant is its name as a string, and any other variant is a table with one
/// key, the variant name, whose value is the payload.
#[derive(Debug)]
pub struct Writer<'out, S: Sink + ?Sized> {
    events: ExternalEnumWriter<Tree<'out, S>>,
}

impl<'out, S: Sink + ?Sized> Writer<'out, S> {
    pub(super) fn new(sink: &'out mut S, bounds: Bounds) -> Self {
        Self {
            events: ExternalEnumWriter::new(Tree::new(sink, bounds)),
        }
    }
}

impl<S: Sink + ?Sized> ValueWriter for Writer<'_, S> {
    fn write(&mut self, path: &ModelPath<'_>, event: Event<'_>) -> Result<(), ModelError> {
        self.events.write(path, event)
    }

    fn finish(&mut self, path: &ModelPath<'_>) -> Result<(), ModelError> {
        self.events.finish(path)
    }
}

#[derive(Debug)]
struct Tree<'out, S: Sink + ?Sized> {
    sink: &'out mut S,
    bounds: Bounds,
    account: Account,
    nodes: Vec<Node>,
    frames: Vec<Frame>,
    root: Option<usize>,
    depth: u64,
    /// Bytes the parser charges to read this model back, so a completed
    /// document is never one the same `Bounds` refuse to admit.
    reader_bytes: u64,
    complete: bool,
}

#[derive(Debug)]
enum Body {
    Table,
    Array,
    Atom(Scalar),
    Time(String),
}

#[derive(Debug)]
struct Node {
    parent: Option<usize>,
    key: Option<Cow<'static, str>>,
    body: Body,
    children: Vec<usize>,
    /// Length of the escaped JSON pointer the parser retains for this node.
    path_len: usize,
}

#[derive(Debug)]
enum Frame {
    Table {
        node: usize,
        map: bool,
        key: Option<Cow<'static, str>>,
        members: Option<usize>,
        seen: usize,
    },
    Array {
        node: usize,
        members: Option<usize>,
    },
    Wrapped {
        has_child: bool,
    },
}

impl<S: Sink + ?Sized> DocumentStorage for Tree<'_, S> {
    type Admission = Ceiling;

    fn document_memory<T, E>(
        &mut self,
        body: impl FnOnce(&mut Memory<'_, Ceiling>) -> Result<T, E>,
    ) -> Result<T, E> {
        self.account.memory(body)
    }
}

impl<'out, S: Sink + ?Sized> Tree<'out, S> {
    fn new(sink: &'out mut S, bounds: Bounds) -> Self {
        Self {
            sink,
            bounds,
            account: Account::new(bounds.max_model_bytes),
            nodes: Vec::new(),
            frames: Vec::new(),
            root: None,
            depth: 0,
            reader_bytes: 0,
            complete: false,
        }
    }

    fn text(&mut self, path: &ModelPath<'_>, text: &str) -> Result<String, ModelError> {
        self.account.admit(path, |memory| memory.string(text))
    }

    fn slot(
        &mut self,
        path: &ModelPath<'_>,
    ) -> Result<(Option<usize>, Option<Cow<'static, str>>), ModelError> {
        for frame in self.frames.iter_mut().rev() {
            match frame {
                Frame::Wrapped { has_child } => {
                    if *has_child {
                        return Err(ModelError::mismatch(path, "one wrapped TOML value"));
                    }
                    *has_child = true;
                }
                Frame::Table { node, key, .. } => {
                    let key = key
                        .take()
                        .ok_or_else(|| ModelError::mismatch(path, "named TOML member"))?;
                    return Ok((Some(*node), Some(key)));
                }
                Frame::Array { node, .. } => return Ok((Some(*node), None)),
            }
        }
        if self.root.is_some() {
            return Err(ModelError::mismatch(path, "one TOML root table"));
        }
        Ok((None, None))
    }

    fn add(&mut self, path: &ModelPath<'_>, body: Body) -> Result<usize, ModelError> {
        if self.depth > u64::from(self.bounds.max_depth) {
            return Err(super::limit(
                path,
                "TOML nesting",
                u64::from(self.bounds.max_depth),
            ));
        }
        if self.nodes.len() as u64 >= u64::from(self.bounds.max_nodes) {
            return Err(super::limit(
                path,
                "model nodes",
                u64::from(self.bounds.max_nodes),
            ));
        }
        let (parent, key) = self.slot(path)?;
        if parent.is_none() && !matches!(body, Body::Table) {
            return Err(ModelError::mismatch(path, "TOML root table"));
        }
        let index = self.nodes.len();
        let path_len = parent.map_or(0, |parent| {
            cost::path_len(
                self.nodes[parent].path_len,
                key.as_deref(),
                self.nodes[parent].children.len(),
            )
        });
        let scalar_bytes = match &body {
            Body::Atom(Scalar::String(text)) | Body::Time(text) => text.len(),
            _ => 0,
        };
        self.reader_bytes = self.reader_bytes.saturating_add(cost::node(
            path_len,
            scalar_bytes,
            key.as_deref().map(str::len),
        ));
        if self.reader_bytes > self.bounds.max_model_bytes {
            return Err(reader_limit(path, self.bounds));
        }
        self.account.admit(path, |memory| {
            memory.push(
                &mut self.nodes,
                Node {
                    parent,
                    key,
                    body,
                    children: Vec::new(),
                    path_len,
                },
            )?;
            if let Some(parent) = parent {
                memory.push(&mut self.nodes[parent].children, index)?;
            }
            Ok(())
        })?;
        if parent.is_none() {
            self.root = Some(index);
        }
        Ok(index)
    }

    fn begin(
        &mut self,
        path: &ModelPath<'_>,
        kind: &Compound<'_>,
        members: Option<usize>,
    ) -> Result<(), ModelError> {
        let frame = match kind {
            Compound::Record | Compound::Map => Frame::Table {
                node: self.add(path, Body::Table)?,
                map: *kind == Compound::Map,
                key: None,
                members,
                seen: 0,
            },
            Compound::Sequence | Compound::Tuple => Frame::Array {
                node: self.add(path, Body::Array)?,
                members,
            },
            Compound::Some | Compound::Newtype if matches!(members, None | Some(1)) => {
                Frame::Wrapped { has_child: false }
            }
            Compound::Some | Compound::Newtype => {
                return Err(ModelError::mismatch(
                    path,
                    "one declared wrapped TOML value",
                ));
            }
            _ => return Err(ModelError::mismatch(path, "compound representable in TOML")),
        };
        let container = !matches!(frame, Frame::Wrapped { .. });
        self.account
            .admit(path, |memory| memory.push(&mut self.frames, frame))?;
        self.depth += u64::from(container);
        Ok(())
    }

    fn key(&mut self, path: &ModelPath<'_>, name: &str, map_key: bool) -> Result<(), ModelError> {
        // A map key may sit inside newtype wrappers that `awaiting_map_key`
        // already filled; a field name must be the innermost frame.
        let frame = if map_key {
            self.frames
                .iter_mut()
                .rev()
                .find(|frame| !matches!(frame, Frame::Wrapped { .. }))
        } else {
            self.frames.last_mut()
        };
        let Some(Frame::Table {
            key,
            map,
            members,
            seen,
            ..
        }) = frame
        else {
            return Err(ModelError::mismatch(path, "TOML table field"));
        };
        if key.is_some() || *map != map_key {
            return Err(ModelError::mismatch(path, "next TOML table key"));
        }
        if *members == Some(*seen) {
            return Err(ModelError::mismatch(
                path,
                "declared TOML table member count",
            ));
        }
        let next = seen
            .checked_add(1)
            .ok_or_else(|| ModelError::mismatch(path, "representable TOML table member count"))?;
        *key = Some(
            self.account
                .admit(path, |memory| path.retain_name(name, memory))?,
        );
        *seen = next;
        Ok(())
    }

    /// Whether the next scalar is a map key: the innermost frame that is not a
    /// fresh newtype wrapper is a map table with no pending key. Consuming the
    /// key marks every wrapper in between as filled.
    fn awaiting_map_key(&mut self) -> bool {
        let depth = self
            .frames
            .iter()
            .rev()
            .take_while(|frame| matches!(frame, Frame::Wrapped { has_child: false }))
            .count();
        let Some(index) = self.frames.len().checked_sub(depth + 1) else {
            return false;
        };
        if !matches!(
            self.frames[index],
            Frame::Table {
                map: true,
                key: None,
                ..
            }
        ) {
            return false;
        }
        for frame in &mut self.frames[index + 1..] {
            if let Frame::Wrapped { has_child } = frame {
                *has_child = true;
            }
        }
        true
    }

    fn scalar(&mut self, path: &ModelPath<'_>, scalar: EventScalar<'_>) -> Result<(), ModelError> {
        if self.awaiting_map_key() {
            return match scalar {
                EventScalar::Text(text) => self.key(path, &text, true),
                EventScalar::Char(ch) => self.key(path, ch.encode_utf8(&mut [0; 4]), true),
                _ => Err(ModelError::mismatch(path, "text TOML map key")),
            };
        }
        if matches!(scalar, EventScalar::None) {
            let Some(Frame::Table {
                map: false, key, ..
            }) = self.frames.last_mut()
            else {
                return Err(ModelError::mismatch(
                    path,
                    "TOML value (null has no TOML spelling)",
                ));
            };
            let key = key.take().ok_or_else(|| {
                ModelError::mismatch(path, "named field for an absent TOML value")
            })?;
            if let Cow::Owned(key) = key {
                self.account
                    .admit(path, |memory| memory.release_string(key))?;
            }
            return Ok(());
        }
        let integer_range = || ModelError::mismatch(path, "signed 64-bit TOML integer");
        let atom = |scalar| Body::Atom(scalar);
        let body = match scalar {
            EventScalar::Bool(value) => atom(Scalar::Boolean(value)),
            EventScalar::Signed(value) => atom(Scalar::Integer(
                i64::try_from(value).map_err(|_| integer_range())?,
            )),
            EventScalar::Unsigned(value) => atom(Scalar::Integer(
                i64::try_from(value).map_err(|_| integer_range())?,
            )),
            EventScalar::Float32(value) if value.is_nan() => atom(Scalar::Float(Float::Nan {
                negative: value.is_sign_negative(),
            })),
            EventScalar::Float32(value) => atom(Scalar::Float(float(f64::from(value)))),
            EventScalar::Float64(value) => atom(Scalar::Float(float(value))),
            EventScalar::Text(text) => atom(Scalar::String(self.text(path, &text)?)),
            EventScalar::Char(ch) => atom(Scalar::String(
                self.text(path, ch.encode_utf8(&mut [0; 4]))?,
            )),
            EventScalar::Temporal { kind, text } => {
                if text.len() as u64 > self.bounds.max_source_bytes {
                    return Err(super::limit(
                        path,
                        "output bytes",
                        self.bounds.max_source_bytes,
                    ));
                }
                let normalized = self
                    .account
                    .admit(path, |memory| temporal::normalize(&text, kind, memory))?
                    .ok_or_else(|| {
                        ModelError::mismatch(path, "valid TOML temporal value of the supplied kind")
                    })?;
                Body::Time(normalized)
            }
            EventScalar::Unit | EventScalar::None => {
                return Err(ModelError::mismatch(
                    path,
                    "TOML value (null has no TOML spelling)",
                ));
            }
            _ => return Err(ModelError::mismatch(path, "scalar representable in TOML")),
        };
        self.add(path, body).map(|_| ())
    }

    fn sort_keys(&mut self, path: &ModelPath<'_>) -> Result<(), ModelError> {
        for index in 0..self.nodes.len() {
            if !matches!(self.nodes[index].body, Body::Table) {
                continue;
            }
            let mut children = std::mem::take(&mut self.nodes[index].children);
            children.sort_unstable_by(|&a, &b| self.nodes[a].key.cmp(&self.nodes[b].key));
            let duplicate = children
                .windows(2)
                .find(|pair| self.nodes[pair[0]].key == self.nodes[pair[1]].key)
                .and_then(|pair| self.nodes[pair[0]].key.as_deref());
            if let Some(key) = duplicate {
                return Err(ModelError::mismatch(
                    &path.key(key),
                    "unique TOML table key",
                ));
            }
            self.nodes[index].children = children;
        }
        Ok(())
    }

    fn end(&mut self, path: &ModelPath<'_>) -> Result<(), ModelError> {
        let container = match self.frames.last() {
            Some(Frame::Table {
                key: None,
                members,
                seen,
                ..
            }) if members.is_none_or(|count| count == *seen) => true,
            Some(Frame::Array { node, members })
                if members.is_none_or(|count| count == self.nodes[*node].children.len()) =>
            {
                true
            }
            Some(Frame::Wrapped { has_child: true }) => false,
            _ => {
                return Err(ModelError::mismatch(
                    path,
                    "complete TOML compound with its declared members",
                ));
            }
        };
        self.frames.pop();
        self.depth -= u64::from(container);
        Ok(())
    }
}

impl<S: Sink + ?Sized> ValueWriter for Tree<'_, S> {
    fn write(&mut self, path: &ModelPath<'_>, event: Event<'_>) -> Result<(), ModelError> {
        if self.complete {
            return Err(ModelError::mismatch(path, "one TOML document"));
        }
        match event {
            Event::Field(name) => self.key(path, &name, false),
            Event::Begin { kind, members } => self.begin(path, &kind, members),
            Event::Scalar(scalar) => self.scalar(path, scalar),
            Event::End => self.end(path),
            _ => Err(ModelError::mismatch(path, "TOML model event")),
        }
    }

    fn finish(&mut self, path: &ModelPath<'_>) -> Result<(), ModelError> {
        let root = self
            .root
            .ok_or_else(|| ModelError::mismatch(path, "TOML root table"))?;
        if self.complete || !self.frames.is_empty() {
            return Err(ModelError::mismatch(path, "one complete TOML root table"));
        }
        self.complete = true;
        self.sort_keys(path)?;
        // Measure first, into nowhere, so a document the output limit or the
        // reader's retained-model limit would refuse writes no byte. The
        // measuring pass takes the same storage budget as the writing pass.
        let mut measuring = self.account.fork();
        emit::document(
            &mut std::io::sink(),
            &self.nodes,
            root,
            &mut measuring,
            self.bounds,
            self.reader_bytes,
            path,
        )?;
        emit::document(
            self.sink,
            &self.nodes,
            root,
            &mut self.account,
            self.bounds,
            self.reader_bytes,
            path,
        )
    }
}

/// The refusal for a document whose retained model the reader would not admit.
pub(super) fn reader_limit(path: &ModelPath<'_>, bounds: Bounds) -> ModelError {
    super::limit(
        path,
        "model bytes a reader must admit",
        bounds.max_model_bytes,
    )
}

fn float(value: f64) -> Float {
    if value.is_nan() {
        Float::Nan {
            negative: value.is_sign_negative(),
        }
    } else if value.is_infinite() {
        Float::Infinity {
            negative: value.is_sign_negative(),
        }
    } else {
        Float::Finite(value)
    }
}
