// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Bounded streams of independent models. Each record uses the same codec as
//! a standalone document. A decoded value can borrow its frame until the next
//! read. Async callbacks supply the transport and executor, including on wasm.
//! Each callback must report all progress when it returns ready, and must not
//! consume input or commit output if cancelled while pending.

use std::{fmt, io, ops::Range};

use purrdf_lex::allocation::{Memory, Resident};

use crate::{Codec, Decode, Encode, InputLimits, ModelError, ModelPath, Sink, decode, encode};

/// Boundaries between consecutive documents.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Framing {
    /// One document per line, for example compact JSON. Accept CRLF and a
    /// final unterminated line. Empty lines reach the codec as empty input.
    Lines,
    /// An eight-byte little-endian byte count followed by the exact document.
    /// Suitable for arbitrary binary and multiline codecs.
    LengthPrefixed,
}

#[derive(Debug)]
enum Failure {
    Transport(io::Error),
    Length { bytes: u128, limit: usize },
    Truncated { expected: u128, received: usize },
    ReadCount { offered: usize, reported: usize },
    LineBreak { offset: usize },
    Pending { remaining: usize },
}

impl fmt::Display for Failure {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transport(cause) => cause.fmt(out),
            Self::Length { bytes, limit } => {
                write!(out, "frame of {bytes} bytes exceeds {limit} bytes")
            }
            Self::Truncated { expected, received } => {
                write!(out, "received {received} of {expected} frame bytes")
            }
            Self::ReadCount { offered, reported } => write!(
                out,
                "reader reported {reported} bytes for a {offered}-byte buffer"
            ),
            Self::LineBreak { offset } => write!(out, "line break in a record at byte {offset}"),
            Self::Pending { remaining } => write!(out, "{remaining} bytes still pending"),
        }
    }
}
thin_rust_error::error_sources!(Failure, Transport);
impl thin_rust_error::StructuredError for Failure {
    thin_rust_error::error_visit! {
        Transport(cause) => "model-stream-read" { "cause" => Cause(cause) },
        Length { bytes, limit } => "model-frame-length" { "bytes" => ByteCount(*bytes), "limit" => ByteCount(*limit as u128) },
        Truncated { expected, received } => "model-frame-truncated" { "expected" => ByteCount(*expected), "received" => ByteCount(*received as u128) },
        ReadCount { offered, reported } => "model-stream-read-count" { "offered" => ByteCount(*offered as u128), "reported" => ByteCount(*reported as u128) },
        LineBreak { offset } => "model-frame-line-break" { "offset" => ByteCount(*offset as u128) },
        Pending { remaining } => "model-frame-pending" { "remaining" => ByteCount(*remaining as u128) },
    }
}

fn refused(cause: Failure) -> ModelError {
    ModelError::malformed(&ModelPath::root(), "model stream frame", cause)
}

/// A reusable buffered source. The payload ceiling applies separately to each
/// record. The read buffer grows up to that ceiling plus framing bytes.
/// Discard the reader on a framing failure. A codec failure consumes one frame.
#[derive(Debug)]
pub struct Reader {
    framing: Framing,
    limits: InputLimits,
    bytes: Vec<u8>,
    start: usize,
    end: usize,
    scanned: usize,
    eof: bool,
}

enum Step {
    Ready(Range<usize>),
    End,
    Fill,
}

impl Reader {
    /// Start at a record boundary without allocating.
    #[must_use]
    pub const fn new(framing: Framing, limits: InputLimits) -> Self {
        Self {
            framing,
            limits,
            bytes: Vec::new(),
            start: 0,
            end: 0,
            scanned: 0,
            eof: false,
        }
    }

    fn step(&mut self) -> Result<Step, ModelError> {
        let input = &self.bytes[self.start..self.end];
        if self.eof && input.is_empty() {
            return Ok(Step::End);
        }
        let limit = self.limits.max_bytes;
        let ready = match self.framing {
            Framing::Lines => {
                let lf = purrdf_lex::scan::find_byte(&input[self.scanned..], b'\n')
                    .map(|n| n + self.scanned);
                self.scanned = input.len();
                let end = lf.unwrap_or(input.len());
                let length =
                    end - usize::from((lf.is_some() || !self.eof) && input[..end].ends_with(b"\r"));
                if length > limit {
                    return Err(ModelError::input_limit(&ModelPath::root(), length, limit));
                }
                (lf.is_some() || self.eof).then_some((0..length, end + usize::from(lf.is_some())))
            }
            Framing::LengthPrefixed => {
                let expected = if let Some(prefix) = input.first_chunk::<8>() {
                    let bytes = u64::from_le_bytes(*prefix);
                    if bytes > limit as u64 {
                        return Err(refused(Failure::Length {
                            bytes: bytes.into(),
                            limit,
                        }));
                    }
                    8 + u128::from(bytes)
                } else {
                    8
                };
                if expected <= input.len() as u128 {
                    let end = usize::try_from(expected)
                        .expect("the complete frame fits in the input slice");
                    Some((8..end, end))
                } else if self.eof {
                    return Err(refused(Failure::Truncated {
                        expected,
                        received: input.len(),
                    }));
                } else {
                    None
                }
            }
        };
        if let Some((range, consumed)) = ready {
            let frame = self.start + range.start..self.start + range.end;
            self.start += consumed;
            self.scanned = 0;
            return Ok(Step::Ready(frame));
        }
        if self.start != 0 {
            self.bytes.copy_within(self.start..self.end, 0);
            self.end -= self.start;
            self.start = 0;
        }
        if self.end == self.bytes.len() {
            let overhead = if self.framing == Framing::Lines { 2 } else { 8 };
            let size = self
                .end
                .saturating_mul(2)
                .max(8192)
                .min(limit.saturating_add(overhead));
            Memory::resume(&mut Resident, self.bytes.capacity())
                .reserve(&mut self.bytes, size)
                .map_err(|cause| ModelError::storage(&ModelPath::root(), cause))?;
            self.bytes.resize(size, 0);
        }
        Ok(Step::Fill)
    }

    fn filled(&mut self, result: io::Result<usize>) -> Result<(), ModelError> {
        let offered = self.bytes.len() - self.end;
        match result {
            Ok(0) => self.eof = true,
            Ok(n) if n <= offered => self.end += n,
            Ok(reported) => return Err(refused(Failure::ReadCount { offered, reported })),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(cause) => return Err(refused(Failure::Transport(cause))),
        }
        Ok(())
    }

    /// Borrow the next payload or return no value at a clean end of stream.
    ///
    /// # Errors
    /// Propagate framing, storage and input failures. Retry interrupted reads.
    pub fn next_bytes(
        &mut self,
        source: &mut (impl io::Read + ?Sized),
    ) -> Result<Option<&[u8]>, ModelError> {
        loop {
            match self.step()? {
                Step::End => return Ok(None),
                Step::Ready(range) => return Ok(Some(&self.bytes[range])),
                Step::Fill => {
                    let read = source.read(&mut self.bytes[self.end..]);
                    self.filled(read)?;
                }
            }
        }
    }

    /// Decode one frame or return no value at a clean end of stream.
    ///
    /// # Errors
    /// Propagate frame, storage, input and model errors.
    pub fn read<'a, T: Decode<'a>>(
        &'a mut self,
        codec: &impl Codec,
        source: &mut (impl io::Read + ?Sized),
    ) -> Result<Option<T>, ModelError> {
        let limits = self.limits;
        self.next_bytes(source)?
            .map(|bytes| decode(codec, bytes, limits))
            .transpose()
    }

    /// Await just enough input for one record. A zero read means EOF. Retain
    /// completed reads across cancellation, including partial headers.
    ///
    /// # Errors
    /// Propagate frame, storage, input and model errors. Retry interruptions.
    pub async fn read_async<'a, T: Decode<'a>>(
        &'a mut self,
        codec: &(impl Codec + Sync),
        read: impl AsyncFnMut(&mut [u8]) -> io::Result<usize>,
    ) -> Result<Option<T>, ModelError> {
        let limits = self.limits;
        self.next_bytes_async(read)
            .await?
            .map(|bytes| decode(codec, bytes, limits))
            .transpose()
    }

    /// Borrow the next payload across asynchronous reads. A zero read means
    /// EOF. Cancellation preserves the bytes from every completed read.
    ///
    /// # Errors
    /// Propagate framing, storage and input failures. Retry interrupted reads.
    pub async fn next_bytes_async(
        &mut self,
        mut read: impl AsyncFnMut(&mut [u8]) -> io::Result<usize>,
    ) -> Result<Option<&[u8]>, ModelError> {
        loop {
            match self.step()? {
                Step::End => return Ok(None),
                Step::Ready(range) => return Ok(Some(&self.bytes[range])),
                Step::Fill => {
                    let result = read(&mut self.bytes[self.end..]).await;
                    self.filled(result)?;
                }
            }
        }
    }
}

pub(crate) fn append(bytes: &mut Vec<u8>, part: &[u8], limit: usize) -> io::Result<()> {
    // The caller has admitted this append under its payload ceiling.
    let size = bytes.len() + part.len();
    let cap = bytes.capacity();
    if cap < size {
        let target = cap.saturating_mul(2).max(size).min(limit);
        Memory::resume(&mut Resident, cap)
            .reserve(bytes, target)
            .map_err(|cause| thin_rust_error::io_error(io::ErrorKind::Other, cause))?;
    }
    bytes.extend_from_slice(part);
    Ok(())
}

struct Payload<'a> {
    bytes: &'a mut Vec<u8>,
    limit: usize,
    prefix: usize,
}

impl Sink for Payload<'_> {
    fn write_some(&mut self, part: &[u8]) -> io::Result<usize> {
        let attempted = (self.bytes.len() - self.prefix) as u128 + part.len() as u128;
        if attempted > self.limit as u128 {
            return Err(thin_rust_error::io_error(
                io::ErrorKind::FileTooLarge,
                Failure::Length {
                    bytes: attempted,
                    limit: self.limit,
                },
            ));
        }
        append(self.bytes, part, self.limit.saturating_add(self.prefix))?;
        Ok(part.len())
    }
}

/// A reusable writer with at most one pending frame. Encode each record before
/// sending it. A failed encoding exposes no partial payload. A transport failure
/// leaves only the unsent suffix for another drain.
#[derive(Debug)]
pub struct Writer {
    framing: Framing,
    limit: usize,
    bytes: Vec<u8>,
    sent: usize,
}

impl Writer {
    /// Set the maximum encoded payload length, excluding framing bytes.
    #[must_use]
    pub const fn new(framing: Framing, max_bytes: usize) -> Self {
        Self {
            framing,
            limit: max_bytes,
            bytes: Vec::new(),
            sent: 0,
        }
    }

    /// Bytes awaiting delivery, including any unsent framing.
    #[must_use]
    pub fn pending(&self) -> &[u8] {
        &self.bytes[self.sent..]
    }

    /// Encode a new frame. Drain the preceding frame before staging another.
    ///
    /// # Errors
    /// Refuse pending bytes, codec or capacity failures and embedded line
    /// breaks in line mode. A refused frame never reaches the transport.
    pub fn stage(
        &mut self,
        codec: &impl Codec,
        value: &(impl Encode + ?Sized),
    ) -> Result<(), ModelError> {
        if !self.pending().is_empty() {
            return Err(refused(Failure::Pending {
                remaining: self.pending().len(),
            }));
        }
        self.sent = 0;
        self.bytes.clear();
        let result = self.prepare(codec, value);
        if result.is_err() {
            self.bytes.clear();
        }
        result
    }

    fn prepare(
        &mut self,
        codec: &impl Codec,
        value: &(impl Encode + ?Sized),
    ) -> Result<(), ModelError> {
        let path = ModelPath::root();
        let prefix = if self.framing == Framing::LengthPrefixed {
            append(&mut self.bytes, &[0; 8], 8).map_err(|cause| ModelError::sink(&path, cause))?;
            8
        } else {
            0
        };
        encode(
            codec,
            value,
            &mut Payload {
                bytes: &mut self.bytes,
                prefix,
                limit: self.limit,
            },
        )?;
        match self.framing {
            Framing::LengthPrefixed => {
                let length = purrdf_hash::frame::prefix(self.bytes.len() - prefix);
                self.bytes[..prefix].copy_from_slice(&length);
            }
            Framing::Lines => {
                if let Some(offset) = purrdf_lex::scan::find_byte2(&self.bytes, b'\r', b'\n') {
                    return Err(refused(Failure::LineBreak { offset }));
                }
                append(&mut self.bytes, b"\n", self.limit.saturating_add(1))
                    .map_err(|cause| ModelError::sink(&path, cause))?;
            }
        }
        Ok(())
    }

    fn written(&mut self, result: io::Result<usize>) -> Result<(), ModelError> {
        self.sent += crate::accepted(self.pending().len(), result)
            .map_err(|cause| ModelError::sink(&ModelPath::root(), cause))?;
        Ok(())
    }

    /// Send the pending frame, retrying interruptions and short writes.
    ///
    /// # Errors
    /// Return the original sink failure or an invalid write count.
    pub fn drain(&mut self, sink: &mut (impl Sink + ?Sized)) -> Result<(), ModelError> {
        while !self.pending().is_empty() {
            self.written(sink.write_some(self.pending()))?;
        }
        Ok(())
    }

    /// Send the pending frame with backpressure. Resume after cancellation by
    /// draining the same writer again. Completed writes are never replayed.
    ///
    /// # Errors
    /// Return the original sink failure or an invalid write count.
    pub async fn drain_async(
        &mut self,
        mut write: impl AsyncFnMut(&[u8]) -> io::Result<usize>,
    ) -> Result<(), ModelError> {
        while !self.pending().is_empty() {
            let result = write(self.pending()).await;
            self.written(result)?;
        }
        Ok(())
    }
}
