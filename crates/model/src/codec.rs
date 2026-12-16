// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use purrdf_lex::allocation::{Memory, Resident};

use crate::{Decode, Encode, ModelError, ModelPath, ReadHint, Sink, ValueReader, ValueWriter};

/// Open model event streams for an independent byte format.
///
/// Codecs decide how wire syntax maps to model events. They validate
/// the format and enforce any format-specific nesting, allocation or work
/// limits independently of the input byte ceiling in [decode]. Native adapter
/// refusal details can be retained as the cause of a model error.
pub trait Codec {
    /// The reader can borrow codec settings and return values borrowing the input.
    type Reader<'codec, 'de>: ValueReader<'de>
    where
        Self: 'codec;
    /// The writer can borrow codec settings and the caller's destination.
    type Writer<'codec, 'out, S: Sink + ?Sized + 'out>: ValueWriter
    where
        Self: 'codec;

    /// Open a stream over the complete supplied input.
    ///
    /// # Errors
    /// Return a model error if the input cannot begin an instance of this format.
    fn reader<'de>(&self, input: &'de [u8]) -> Result<Self::Reader<'_, 'de>, ModelError>;

    /// Open a stream writing into the caller's destination.
    ///
    /// # Errors
    /// Return a model error if the format cannot initialize output. A failing
    /// destination may have accepted a prefix.
    fn writer<'out, S: Sink + ?Sized + 'out>(
        &self,
        sink: &'out mut S,
    ) -> Result<Self::Writer<'_, 'out, S>, ModelError>;
}

/// Limits enforced before giving input to a format adapter.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InputLimits {
    /// Maximum total bytes of the provided slice, including any trailing data.
    pub max_bytes: usize,
}

/// Decode one complete model value and reject trailing input.
///
/// # Errors
/// Reject an input above the byte ceiling without asking the codec to read it.
/// Propagate codec and model failures at their original paths. Trailing
/// content is reported at the root.
pub fn decode<'de, T: Decode<'de>>(
    codec: &impl Codec,
    input: &'de [u8],
    limits: InputLimits,
) -> Result<T, ModelError> {
    let path = ModelPath::root();
    if input.len() > limits.max_bytes {
        return Err(ModelError::input_limit(
            &path,
            input.len(),
            limits.max_bytes,
        ));
    }
    let mut reader = codec.reader(input)?;
    let value = T::decode(&path, &mut reader)?;
    if reader.read(&path, ReadHint::Any)?.is_some() {
        return Err(ModelError::trailing_input(&path));
    }
    Ok(value)
}

/// Encode one model value into the supplied sink and complete its format.
///
/// # Errors
/// Propagate mapping and codec failures at their original paths. Output is
/// not transactional: if a write or completion fails, the sink can retain
/// all previously accepted bytes, including a prefix of the current value.
pub fn encode(
    codec: &impl Codec,
    value: &(impl Encode + ?Sized),
    sink: &mut (impl Sink + ?Sized),
) -> Result<(), ModelError> {
    let path = ModelPath::root();
    let mut writer = codec.writer(sink)?;
    value.encode(&path, &mut writer)?;
    writer.finish(&path)
}

/// Check whether the selected codec can write this complete model value.
///
/// Run the real writer, including finalization, without retaining or sending
/// its bytes. Validate the original typed value, not a value already narrowed
/// by a projection. This checks writer admission, not a decode round trip or
/// the behavior of a subsequent destination. Codec work and storage bounds
/// still apply.
///
/// # Errors
/// Return the original mapping or codec refusal, including its model path.
pub fn check_encoding(
    codec: &impl Codec,
    value: &(impl Encode + ?Sized),
) -> Result<(), ModelError> {
    encode(codec, value, &mut std::io::sink())
}

pub(crate) fn number_bytes<'a>(
    path: &ModelPath<'_>,
    digits: &'a mut [u8; 40],
    value: impl std::fmt::Display,
) -> Result<&'a [u8], ModelError> {
    use std::io::Write as _;
    // Signed 128-bit integers need at most 40 bytes. Exponent-form binary
    // floats have at most 17 significant digits and a three-digit exponent.
    let mut out = digits.as_mut_slice();
    write!(out, "{value}").map_err(|error| ModelError::sink(path, error))?;
    let used = 40 - out.len();
    Ok(&digits[..used])
}

pub(crate) fn push_resident<T>(
    path: &ModelPath<'_>,
    items: &mut Vec<T>,
    value: T,
) -> Result<(), ModelError> {
    // Vec guarantees that the capacity of an allocated buffer is addressable.
    let bytes = items.capacity() * size_of::<T>();
    Memory::resume(&mut Resident, bytes)
        .push(items, value)
        .map_err(|cause| ModelError::storage(path, cause))
}
