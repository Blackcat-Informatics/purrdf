// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::{borrow::Cow, fmt, io};

use purrdf_lex::{
    allocation::{Ceiling, Memory, growth_capacity},
    yaml as lex,
};

use crate::{
    Compound, DocumentAccount, DocumentStorage, Event, ModelError, ModelPath, Scalar, Sink,
    ValueWriter,
};

use super::{
    WriteLimits, WriteProgress,
    key::{Keys, Refusal},
};

pub(super) struct Counted<'a, S: ?Sized> {
    sink: &'a mut S,
    pub(super) progress: WriteProgress,
}

impl<'a, S: ?Sized> Counted<'a, S> {
    pub(super) fn new(sink: &'a mut S) -> Self {
        Self {
            sink,
            progress: WriteProgress::default(),
        }
    }
}

impl<S: Sink + ?Sized> Sink for Counted<'_, S> {
    fn write_some(&mut self, bytes: &[u8]) -> io::Result<usize> {
        // Refuse an unaccountable offer before asking the sink to accept it.
        if self.progress.bytes.checked_add(bytes.len()).is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "YAML output count exceeds addressable bytes",
            ));
        }
        let accepted = self.sink.write_some(bytes)?;
        // The shared Sink driver rejects an impossible count. Do not report
        // those bytes as confirmed while it propagates that failure.
        if accepted <= bytes.len() {
            self.progress.bytes += accepted;
        }
        Ok(accepted)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Array,
    Record,
    Map,
    Some,
    Newtype,
}

struct Frame {
    kind: Kind,
    count: usize,
    expected: Option<usize>,
    waiting_for_value: bool,
    keys: Keys,
}

impl Frame {
    fn new(kind: Kind, expected: Option<usize>) -> Self {
        Self {
            kind,
            count: 0,
            expected,
            waiting_for_value: false,
            keys: Keys::default(),
        }
    }
}

pub(super) struct Writer {
    limits: WriteLimits,
    scratch: DocumentAccount<Ceiling>,
    frames: Vec<Frame>,
    started: bool,
    depth: usize,
    pub(super) output: String,
}

impl DocumentStorage for Writer {
    type Admission = Ceiling;

    fn document_memory<T, E>(
        &mut self,
        body: impl FnOnce(&mut Memory<'_, Ceiling>) -> Result<T, E>,
    ) -> Result<T, E> {
        self.scratch.document_memory(body)
    }
}

impl Writer {
    pub(super) const fn new(limits: WriteLimits) -> Self {
        Self {
            limits,
            scratch: DocumentAccount::new(Ceiling(limits.max_allocation_bytes)),
            frames: Vec::new(),
            started: false,
            depth: 0,
            output: String::new(),
        }
    }

    fn emit(&mut self, path: &ModelPath<'_>, text: &str) -> Result<(), ModelError> {
        let limit = self.limits.max_document_bytes;
        if text.len() > limit.saturating_sub(self.output.len()) {
            return Err(ModelError::malformed(
                path,
                "bounded YAML output",
                Refusal::Output {
                    attempted: self.output.len() as u128 + text.len() as u128,
                    limit,
                },
            ));
        }
        self.scratch
            .document_memory(|memory| memory.push_str(&mut self.output, text))
            .map_err(|cause| ModelError::storage(path, cause))
    }

    fn value(&mut self, path: &ModelPath<'_>, null: bool) -> Result<(), ModelError> {
        let Some(frame) = self.frames.last_mut() else {
            if self.started {
                return Err(ModelError::mismatch(path, "one YAML document root"));
            }
            self.started = true;
            return self.emit(path, "---\n");
        };
        if frame.expected == Some(frame.count) {
            return Err(ModelError::mismatch(path, "end of YAML compound"));
        }
        let comma = match frame.kind {
            Kind::Array => frame.count > 0,
            Kind::Record | Kind::Map => {
                if !frame.waiting_for_value {
                    return Err(ModelError::mismatch(path, "YAML map key before its value"));
                }
                frame.waiting_for_value = false;
                false
            }
            Kind::Some | Kind::Newtype => {
                if frame.count > 0 {
                    return Err(ModelError::mismatch(path, "one YAML wrapper member"));
                }
                false
            }
        };
        frame.count += 1;
        if null
            && self
                .frames
                .iter()
                .rev()
                .take_while(|frame| matches!(frame.kind, Kind::Some | Kind::Newtype))
                .any(|frame| frame.kind == Kind::Some)
        {
            return Err(ModelError::malformed(
                path,
                "non-null present YAML option",
                Refusal::NullOption,
            ));
        }
        if comma {
            self.emit(path, ", ")?;
        }
        Ok(())
    }

    fn key(
        &mut self,
        path: &ModelPath<'_>,
        kind: Kind,
        scalar: &Scalar<'_>,
    ) -> Result<(), ModelError> {
        // Core has one floating key type. Use the same exact widening for
        // its spelling as for duplicate identity, even in heterogeneous maps.
        let widened;
        let scalar = if let Scalar::Float32(value) = scalar {
            widened = Scalar::Float64(f64::from(*value));
            &widened
        } else {
            scalar
        };
        let frame = self
            .frames
            .last_mut()
            .ok_or_else(|| ModelError::mismatch(path, "YAML mapping frame"))?;
        if frame.kind != kind || frame.waiting_for_value || frame.expected == Some(frame.count) {
            return Err(ModelError::mismatch(path, "YAML map key position"));
        }
        self.scratch.document_memory(|memory| {
            frame.keys.remember(path, scalar, self.output.len(), memory)
        })?;
        let comma = frame.count > 0;
        frame.waiting_for_value = true;
        if comma {
            self.emit(path, ", ")?;
        }
        // Explicit flow keys avoid a simple key's length and line restrictions.
        self.emit(path, "? ")?;
        self.scalar_body(path, scalar)?;
        self.emit(path, " : ")
    }

    fn text(&mut self, path: &ModelPath<'_>, value: &str) -> Result<(), ModelError> {
        let limit = self
            .limits
            .max_document_bytes
            .saturating_sub(self.output.len());
        // Copy a verbatim body directly into the admitted document buffer.
        // Delegate oversized spellings to Lex for the original located refusal.
        if value.len().saturating_add(2) <= limit && lex::unescaped_double_quoted_body(value) {
            // Admit both quotes with the body so the closing quote cannot
            // trigger a second growth of the document buffer.
            let required = self.output.len() + value.len() + 2;
            let capacity = self.output.capacity();
            if required > capacity {
                self.scratch
                    .document_memory(|memory| {
                        memory.reserve_string(
                            &mut self.output,
                            growth_capacity::<u8>(capacity, required)?,
                        )
                    })
                    .map_err(|cause| ModelError::storage(path, cause))?;
            }
            self.output.push('"');
            self.output.push_str(value);
            self.output.push('"');
            return Ok(());
        }
        let lexeme = lex::emit_scalar(
            value,
            lex::EmitStyle::DoubleQuoted,
            lex::ScalarContext::Flow,
            lex::EmitLimits {
                max_output_bytes: limit,
                max_allocation_bytes: self
                    .limits
                    .max_allocation_bytes
                    .saturating_sub(self.scratch.live()),
            },
        )
        .map_err(|error| ModelError::malformed(path, "YAML text spelling", error))?;
        // Lex admitted the temporary spelling under the remaining share of
        // this document's ceiling. Transfer that grant before buffering it.
        self.scratch
            .document_memory(|memory| memory.add_bytes(lexeme.text.capacity()))
            .map_err(|cause| ModelError::storage(path, cause))?;
        self.emit_owned(path, lexeme.text)
    }

    fn emit_owned(&mut self, path: &ModelPath<'_>, text: String) -> Result<(), ModelError> {
        let emitted = self.emit(path, &text);
        let released = self
            .scratch
            .document_memory(|memory| memory.release_string(text))
            .map_err(|cause| ModelError::storage(path, cause));
        emitted.and(released)
    }

    fn display(
        &mut self,
        path: &ModelPath<'_>,
        value: &impl fmt::Display,
    ) -> Result<(), ModelError> {
        let mut digits = [0; 40];
        let bytes = crate::codec::number_bytes(path, &mut digits, value)?;
        let text = std::str::from_utf8(bytes)
            .map_err(|cause| ModelError::malformed(path, "numeric text", cause))?;
        self.emit(path, text)
    }

    fn scalar_body(&mut self, path: &ModelPath<'_>, scalar: &Scalar<'_>) -> Result<(), ModelError> {
        match scalar {
            Scalar::Bool(true) => self.emit(path, "true"),
            Scalar::Bool(false) => self.emit(path, "false"),
            Scalar::Unit | Scalar::None => self.emit(path, "null"),
            Scalar::Text(value) => self.text(path, value),
            Scalar::Char(value) => self.text(path, value.encode_utf8(&mut [0; 4])),
            Scalar::Signed(value) => self.display(path, value),
            Scalar::Unsigned(value) => self.display(path, value),
            Scalar::Float32(value) if value.is_finite() => {
                self.display(path, &format_args!("{value:e}"))
            }
            Scalar::Float64(value) if value.is_finite() => {
                self.display(path, &format_args!("{value:e}"))
            }
            Scalar::Float32(value) => Err(ModelError::malformed(
                path,
                "finite YAML float",
                crate::json::NumberFailure::Float32(value.to_bits()),
            )),
            Scalar::Float64(value) => Err(ModelError::malformed(
                path,
                "finite YAML float",
                crate::json::NumberFailure::Float64(value.to_bits()),
            )),
            Scalar::Bytes(_) => Err(ModelError::mismatch(path, "YAML value other than bytes")),
            Scalar::Temporal { .. } => {
                Err(ModelError::mismatch(path, "non-temporal YAML Core scalar"))
            }
        }
    }

    fn scalar(&mut self, path: &ModelPath<'_>, scalar: &Scalar<'_>) -> Result<(), ModelError> {
        if self
            .frames
            .last()
            .is_some_and(|frame| frame.kind == Kind::Map && !frame.waiting_for_value)
        {
            return self.key(path, Kind::Map, scalar);
        }
        self.value(path, matches!(scalar, Scalar::Unit | Scalar::None))?;
        self.scalar_body(path, scalar)
    }
}

impl ValueWriter for Writer {
    fn write(&mut self, path: &ModelPath<'_>, event: Event<'_>) -> Result<(), ModelError> {
        match event {
            Event::Scalar(value) => self.scalar(path, &value),
            Event::Field(name) => self.key(path, Kind::Record, &Scalar::Text(Cow::Borrowed(&name))),
            Event::Begin { kind, members } => {
                if self
                    .frames
                    .last()
                    .is_some_and(|frame| frame.kind == Kind::Map && !frame.waiting_for_value)
                {
                    return Err(ModelError::malformed(
                        path,
                        "scalar YAML key",
                        Refusal::CollectionKey,
                    ));
                }
                let (kind, opening) = match kind {
                    Compound::Sequence | Compound::Tuple => (Kind::Array, "["),
                    Compound::Map => (Kind::Map, "{"),
                    Compound::Record => (Kind::Record, "{"),
                    Compound::Some => (Kind::Some, ""),
                    Compound::Newtype => (Kind::Newtype, ""),
                    Compound::Variant { .. } | Compound::TaggedVariant { .. } => {
                        return Err(ModelError::mismatch(path, "external enum representation"));
                    }
                };
                if !opening.is_empty() {
                    let limit = self.limits.max_depth;
                    if self.depth == limit {
                        return Err(ModelError::malformed(
                            path,
                            "bounded YAML depth",
                            Refusal::Depth { limit },
                        ));
                    }
                    self.depth += 1;
                }
                self.value(path, false)?;
                self.scratch
                    .document_memory(|memory| {
                        memory.push(&mut self.frames, Frame::new(kind, members))
                    })
                    .map_err(|cause| ModelError::storage(path, cause))?;
                self.emit(path, opening)
            }
            Event::End => {
                let frame = self
                    .frames
                    .pop()
                    .ok_or_else(|| ModelError::mismatch(path, "open YAML compound"))?;
                self.scratch
                    .document_memory(|memory| frame.keys.release(memory))
                    .map_err(|cause| ModelError::storage(path, cause))?;
                let expect = if matches!(frame.kind, Kind::Some | Kind::Newtype) {
                    Some(1)
                } else {
                    frame.expected
                };
                if frame.waiting_for_value || expect.is_some_and(|count| count != frame.count) {
                    return Err(ModelError::mismatch(path, "complete YAML compound"));
                }
                let closing = match frame.kind {
                    Kind::Array => "]",
                    Kind::Map | Kind::Record => "}",
                    Kind::Some | Kind::Newtype => "",
                };
                if !closing.is_empty() {
                    self.depth -= 1;
                }
                self.emit(path, closing)
            }
        }
    }

    fn finish(&mut self, path: &ModelPath<'_>) -> Result<(), ModelError> {
        if !self.started || !self.frames.is_empty() {
            return Err(ModelError::mismatch(path, "complete YAML document"));
        }
        let frames = std::mem::take(&mut self.frames);
        self.scratch
            .document_memory(|memory| memory.release_vec(frames))
            .map_err(|cause| ModelError::storage(path, cause))?;
        self.emit(path, "\n")
    }
}
