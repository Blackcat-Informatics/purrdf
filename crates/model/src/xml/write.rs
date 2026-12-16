// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::{borrow::Cow, fmt};

use super::{Account, Xml};
use crate::{Compound, Event, ModelError, ModelPath, Scalar, Sink, ValueWriter, VariantShape};

mod emit;

type Id = usize;

enum Value {
    Text(Cow<'static, str>),
    Absent,
    Record(Vec<Field>),
    Sequence(Vec<Id>),
    Variant { name: String, value: Id },
    Wrapper(Id),
}

struct Field {
    name: Cow<'static, str>,
    value: Id,
}

enum FrameKind {
    Record {
        fields: Vec<Field>,
        pending: Option<Cow<'static, str>>,
    },
    Sequence(Vec<Id>),
    Variant {
        name: String,
        inner: Option<Id>,
    },
    Wrapper(Option<Id>),
}

struct Frame {
    kind: FrameKind,
    count: Option<usize>,
}

/// The model event writer opened by [`Xml`].
pub struct Writer<'out, S: ?Sized> {
    codec: Xml,
    sink: &'out mut S,
    account: Account,
    values: Vec<Value>,
    frames: Vec<Frame>,
    root: Option<Id>,
    finished: bool,
}

impl<S: ?Sized> fmt::Debug for Writer<'_, S> {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("Writer")
            .field("open_compounds", &self.frames.len())
            .field("finished", &self.finished)
            .finish_non_exhaustive()
    }
}

impl<'out, S: Sink + ?Sized> Writer<'out, S> {
    pub(super) fn new(codec: Xml, sink: &'out mut S) -> Self {
        Self {
            codec,
            sink,
            account: Account::new(codec.limits.max_model_bytes),
            values: Vec::new(),
            frames: Vec::new(),
            root: None,
            finished: false,
        }
    }

    fn begin(
        &mut self,
        path: &ModelPath<'_>,
        compound: Compound<'_>,
        count: Option<usize>,
    ) -> Result<(), ModelError> {
        let kind = match compound {
            Compound::Record => FrameKind::Record {
                fields: Vec::new(),
                pending: None,
            },
            Compound::Sequence => FrameKind::Sequence(Vec::new()),
            Compound::Newtype | Compound::Some => FrameKind::Wrapper(None),
            Compound::Variant {
                name,
                shape: VariantShape::Newtype,
                ..
            } => {
                let name = self.account.admit(path, |mem| mem.string(&name))?;
                FrameKind::Variant { name, inner: None }
            }
            _ => {
                return Err(ModelError::mismatch(
                    path,
                    "record, sequence or a one-value XML wrapper",
                ));
            }
        };
        self.account.admit(path, |mem| {
            mem.push(&mut self.frames, Frame { kind, count })
        })
    }

    fn field(&mut self, path: &ModelPath<'_>, name: &str) -> Result<(), ModelError> {
        let Some(Frame {
            kind: FrameKind::Record { fields, pending },
            ..
        }) = self.frames.last_mut()
        else {
            return Err(ModelError::mismatch(path, "XML record field"));
        };
        if pending.is_some() || fields.iter().any(|field| field.name == name) {
            return Err(ModelError::mismatch(
                path,
                "one value for each distinct XML model field",
            ));
        }
        *pending = Some(
            self.account
                .admit(path, |mem| path.retain_name(name, mem))?,
        );
        Ok(())
    }

    fn scalar(&mut self, path: &ModelPath<'_>, scalar: Scalar<'_>) -> Result<(), ModelError> {
        let text = match scalar {
            Scalar::None => return self.accept(path, Value::Absent),
            Scalar::Unit => Cow::Borrowed(""),
            Scalar::Text(text) => Cow::Owned(self.account.admit(path, |mem| mem.string(&text))?),
            Scalar::Char(value) => Cow::Owned(self.account.admit(path, |mem| mem.format(&value))?),
            Scalar::Bool(value) => Cow::Borrowed(if value { "true" } else { "false" }),
            Scalar::Signed(value) => {
                Cow::Owned(self.account.admit(path, |mem| mem.format(&value))?)
            }
            Scalar::Unsigned(value) => {
                Cow::Owned(self.account.admit(path, |mem| mem.format(&value))?)
            }
            Scalar::Float32(value) => {
                Cow::Owned(self.account.admit(path, |mem| mem.format(&value))?)
            }
            Scalar::Float64(value) => {
                Cow::Owned(self.account.admit(path, |mem| mem.format(&value))?)
            }
            _ => return Err(ModelError::mismatch(path, "an XML lexical scalar")),
        };
        self.accept(path, Value::Text(text))
    }

    fn close(&mut self, path: &ModelPath<'_>) -> Result<(), ModelError> {
        let Some(Frame { kind, count }) = self.frames.pop() else {
            return Err(ModelError::mismatch(path, "an open XML model compound"));
        };
        let (value, actual) = match kind {
            FrameKind::Record {
                fields,
                pending: None,
            } => {
                let len = fields.len();
                (Value::Record(fields), len)
            }
            FrameKind::Sequence(items) => {
                let len = items.len();
                (Value::Sequence(items), len)
            }
            FrameKind::Variant {
                name,
                inner: Some(value),
            } => (Value::Variant { name, value }, 1),
            FrameKind::Wrapper(Some(value)) => (Value::Wrapper(value), 1),
            _ => {
                return Err(ModelError::mismatch(
                    path,
                    "a value for every XML field or wrapper",
                ));
            }
        };
        if count.is_some_and(|count| count != actual) {
            return Err(ModelError::mismatch(
                path,
                "the declared XML model member count",
            ));
        }
        self.accept(path, value)
    }

    fn accept(&mut self, path: &ModelPath<'_>, value: Value) -> Result<(), ModelError> {
        let id = self.values.len();
        self.account
            .admit(path, |mem| mem.push(&mut self.values, value))?;
        match self.frames.last_mut().map(|frame| &mut frame.kind) {
            None if self.root.is_none() => self.root = Some(id),
            Some(FrameKind::Record { fields, pending }) => {
                let name = pending.take().ok_or_else(|| {
                    ModelError::mismatch(path, "a named XML field before its value")
                })?;
                self.account
                    .admit(path, |mem| mem.push(fields, Field { name, value: id }))?;
            }
            Some(FrameKind::Sequence(items)) => {
                self.account.admit(path, |mem| mem.push(items, id))?;
            }
            Some(FrameKind::Variant { inner, .. } | FrameKind::Wrapper(inner))
                if inner.is_none() =>
            {
                *inner = Some(id);
            }
            _ => {
                return Err(ModelError::mismatch(
                    path,
                    "exactly one value for this XML model position",
                ));
            }
        }
        Ok(())
    }
}

impl<S: Sink + ?Sized> ValueWriter for Writer<'_, S> {
    fn write(&mut self, path: &ModelPath<'_>, event: Event<'_>) -> Result<(), ModelError> {
        if self.finished {
            return Err(ModelError::mismatch(path, "an unfinished XML writer"));
        }
        match event {
            Event::Begin { kind, members } => self.begin(path, kind, members),
            Event::Field(name) => self.field(path, &name),
            Event::Scalar(value) => self.scalar(path, value),
            Event::End => self.close(path),
        }
    }

    fn finish(&mut self, path: &ModelPath<'_>) -> Result<(), ModelError> {
        let Some(root) = self
            .root
            .filter(|_| self.frames.is_empty() && !self.finished)
        else {
            return Err(ModelError::mismatch(path, "one complete XML model value"));
        };
        // A destination can retain a prefix on error. Never initiate a
        // second write of the document after a terminal attempt.
        self.finished = true;
        let frames = std::mem::take(&mut self.frames);
        self.account.admit(path, |mem| mem.release_vec(frames))?;
        emit::emit(
            self.codec,
            self.sink,
            &self.values,
            &mut self.account,
            path,
            root,
        )
    }
}
