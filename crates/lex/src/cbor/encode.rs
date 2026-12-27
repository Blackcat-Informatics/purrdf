// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The CBOR encoders: as-is and RFC 8949 §4.2.1 core deterministic, streamed
//! over a heap work list.

use std::{
    collections::{TryReserveError, VecDeque},
    io::{self, Write},
};

use super::Value;
use super::head::{self, ARRAY, BYTES, MAP, SIMPLE, TAG, TEXT};
use crate::walk::try_push as push;

/// The binary16 bit pattern that is exactly `value`, when there is one.
fn f16_bits(value: f64) -> Option<u16> {
    let bits = value.to_bits();
    let sign = ((bits >> 63) as u16) << 15;
    let exponent = ((bits >> 52) & 0x7ff) as i32;
    let mantissa = bits & ((1 << 52) - 1);
    if exponent == 0x7ff {
        // An infinity, or a NaN whose payload fits ten bits.
        return (mantissa & ((1 << 42) - 1) == 0)
            .then_some(sign | 0x7c00 | (mantissa >> 42) as u16);
    }
    if exponent == 0 {
        // Zero keeps its sign; a binary64 subnormal is far below binary16.
        return (mantissa == 0).then_some(sign);
    }
    let unbiased = exponent - 1023;
    if (-14..=15).contains(&unbiased) {
        return (mantissa & ((1 << 42) - 1) == 0)
            .then_some(sign | (((unbiased + 15) as u16) << 10) | (mantissa >> 42) as u16);
    }
    if (-24..-14).contains(&unbiased) {
        // A binary16 subnormal: the value is m * 2^-24 for an integer m < 1024.
        let significand = (1_u64 << 52) | mantissa;
        let shift = (52 - (unbiased + 24)) as u32;
        return (significand & ((1_u64 << shift) - 1) == 0)
            .then_some(sign | (significand >> shift) as u16);
    }
    None
}

/// The binary32 bit pattern that is exactly `value`, when there is one.
fn f32_bits(value: f64) -> Option<u32> {
    let bits = value.to_bits();
    let sign = ((bits >> 63) as u32) << 31;
    let exponent = ((bits >> 52) & 0x7ff) as i32;
    let mantissa = bits & ((1 << 52) - 1);
    if exponent == 0x7ff {
        return (mantissa & ((1 << 29) - 1) == 0)
            .then_some(sign | 0x7f80_0000 | (mantissa >> 29) as u32);
    }
    if exponent == 0 {
        return (mantissa == 0).then_some(sign);
    }
    let unbiased = exponent - 1023;
    if (-126..=127).contains(&unbiased) {
        return (mantissa & ((1 << 29) - 1) == 0)
            .then_some(sign | (((unbiased + 127) as u32) << 23) | (mantissa >> 29) as u32);
    }
    if (-149..-126).contains(&unbiased) {
        let significand = (1_u64 << 52) | mantissa;
        let shift = (52 - (unbiased + 149)) as u32;
        return (significand & ((1_u64 << shift) - 1) == 0)
            .then_some(sign | (significand >> shift) as u32);
    }
    None
}

/// The shortest float item that is exactly `value`: `f9` + binary16, `fa` +
/// binary32 or `fb` + binary64, comparing bit patterns.
pub(crate) fn float_item(value: f64) -> ([u8; 9], usize) {
    let mut bytes = [0_u8; 9];
    if let Some(half) = f16_bits(value) {
        bytes[0] = 0xf9;
        bytes[1..3].copy_from_slice(&half.to_be_bytes());
        (bytes, 3)
    } else if let Some(single) = f32_bits(value) {
        bytes[0] = 0xfa;
        bytes[1..5].copy_from_slice(&single.to_be_bytes());
        (bytes, 5)
    } else {
        bytes[0] = 0xfb;
        bytes[1..9].copy_from_slice(&value.to_bits().to_be_bytes());
        (bytes, 9)
    }
}

/// Visit the shortest CBOR float item that preserves every 64-bit float bit.
pub fn with_encoded_float<R>(value: f64, visit: impl FnOnce(&[u8]) -> R) -> R {
    let (item, length) = float_item(value);
    visit(&item[..length])
}

/// Visit the shortest CBOR float item that preserves every 32-bit float bit.
pub fn with_encoded_float32<R>(value: f32, visit: impl FnOnce(&[u8]) -> R) -> R {
    let wide = super::decode::f32_to_f64_bits(value.to_bits());
    with_encoded_float(f64::from_bits(wide), visit)
}

/// Convert a 64-bit float to a 32-bit float only if every bit survives widening.
pub(crate) fn exact_float32(value: f64) -> Option<f32> {
    f32_bits(value).map(f32::from_bits)
}

/// Write a value that owns no value; `false` for a container, which the
/// caller walks.
#[derive(Clone, Copy)]
enum FloatEncoding {
    Shortest,
    Wide,
    LegacyShortest,
    LegacyWide,
}

fn write_scalar<W: Write + ?Sized>(
    value: &Value,
    out: &mut W,
    floats: FloatEncoding,
) -> io::Result<bool> {
    match value {
        Value::Integer(integer) => {
            let (major, argument) = integer.head();
            head::write_head(out, major, argument)?;
        }
        Value::Bytes(bytes) => {
            head::write_head(out, BYTES, bytes.len() as u64)?;
            out.write_all(bytes)?;
        }
        Value::Text(text) => {
            head::write_head(out, TEXT, text.len() as u64)?;
            out.write_all(text.as_bytes())?;
        }
        Value::Float(float) if matches!(floats, FloatEncoding::Wide) => {
            out.write_all(&[0xfb])?;
            out.write_all(&float.to_bits().to_be_bytes())?;
        }
        Value::Float(float)
            if matches!(
                floats,
                FloatEncoding::LegacyShortest | FloatEncoding::LegacyWide
            ) =>
        {
            if float.is_nan() {
                out.write_all(&[0xf9, 0x7e, 0x00])?;
            } else if float.is_infinite() {
                out.write_all(&[
                    0xf9,
                    if float.is_sign_negative() { 0xfc } else { 0x7c },
                    0x00,
                ])?;
            } else if matches!(floats, FloatEncoding::LegacyWide) {
                out.write_all(&[0xfb])?;
                out.write_all(&float.to_bits().to_be_bytes())?;
            } else {
                let (bytes, len) = float_item(*float);
                out.write_all(&bytes[..len])?;
            }
        }
        Value::Float(float) => {
            let (bytes, len) = float_item(*float);
            out.write_all(&bytes[..len])?;
        }
        Value::Bool(false) => out.write_all(&[0xf4])?,
        Value::Bool(true) => out.write_all(&[0xf5])?,
        Value::Null => out.write_all(&[0xf6])?,
        Value::Simple(simple) => head::write_head(out, SIMPLE, u64::from(*simple))?,
        Value::Tag(..) | Value::Array(_) | Value::Map(_) => return Ok(false),
    }
    Ok(true)
}

use super::decode::{BorrowedItem, DecodeError};
use super::value_ref::{Entries, ValueRef, Values};

#[derive(Debug)]
/// An original output failure or refusal while inspecting validated source bytes.
pub enum WriteError {
    /// Original writer failure.
    Io(thin_rust_error::IoFailure),
    /// Original CBOR inspection refusal.
    Decode(DecodeError),
    /// The map-only writer was given another item kind.
    ExpectedMap,
}

impl std::fmt::Display for WriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => error.fmt(f),
            Self::Decode(error) => error.fmt(f),
            Self::ExpectedMap => f.write_str("canonical map writer requires a map"),
        }
    }
}
thin_rust_error::error_sources!(WriteError, Io, Decode);
impl thin_rust_error::StructuredError for WriteError {
    thin_rust_error::error_visit! {
        Io(cause) => "cbor-write-io" { "cause" => Cause(cause) },
        Decode(cause) => "cbor-write-source" { "cause" => Cause(cause) },
        ExpectedMap => "cbor-write-map-required" {},
    }
}

thin_rust_error::variant_from!(WriteError {
    Io(thin_rust_error::IoFailure), Decode(DecodeError)
});
#[derive(Debug)]
enum WriteFault {
    Io(io::Error),
    Decode(DecodeError),
    Allocation(TryReserveError),
}
thin_rust_error::variant_from!(WriteFault { Io(io::Error), Decode(DecodeError), Allocation(TryReserveError) });
impl From<WriteFault> for WriteError {
    fn from(error: WriteFault) -> Self {
        match error {
            WriteFault::Io(error) => Self::Io(error.into()),
            WriteFault::Decode(error) => Self::Decode(error),
            WriteFault::Allocation(error) => Self::Decode(DecodeError::allocation(error, 0)),
        }
    }
}

trait Encodable: Copy {
    type Values: Iterator<Item = Result<Self, DecodeError>>;
    type Entries: Iterator<Item = Result<(Self, Self), DecodeError>>;
    fn scalar<W: Write + ?Sized>(
        self,
        out: &mut W,
        floats: FloatEncoding,
    ) -> Result<bool, WriteFault>;
    fn excluded(self, excluded: &[&str]) -> Result<bool, DecodeError>;
    fn tag(self) -> Option<(u64, Self)>;
    fn array(self) -> Result<Option<(usize, Self::Values)>, DecodeError>;
    fn map(self) -> Result<Option<(usize, Self::Entries)>, DecodeError>;
}

fn owned_child(value: &Value) -> Result<&Value, DecodeError> {
    Ok(value)
}
fn owned_entry(entry: &(Value, Value)) -> Result<(&Value, &Value), DecodeError> {
    Ok((&entry.0, &entry.1))
}

impl<'v> Encodable for &'v Value {
    type Values = core::iter::Map<
        core::slice::Iter<'v, Value>,
        fn(&'v Value) -> Result<&'v Value, DecodeError>,
    >;
    type Entries = core::iter::Map<
        core::slice::Iter<'v, (Value, Value)>,
        fn(&'v (Value, Value)) -> Result<(&'v Value, &'v Value), DecodeError>,
    >;

    fn scalar<W: Write + ?Sized>(
        self,
        out: &mut W,
        floats: FloatEncoding,
    ) -> Result<bool, WriteFault> {
        write_scalar(self, out, floats).map_err(WriteFault::Io)
    }
    fn excluded(self, excluded: &[&str]) -> Result<bool, DecodeError> {
        Ok(self.as_text().is_some_and(|text| excluded.contains(&text)))
    }
    fn tag(self) -> Option<(u64, Self)> {
        match self {
            Value::Tag(tag, item) => Some((*tag, item.as_ref())),
            _ => None,
        }
    }
    fn array(self) -> Result<Option<(usize, Self::Values)>, DecodeError> {
        Ok(match self {
            Value::Array(items) => Some((items.len(), items.iter().map(owned_child))),
            _ => None,
        })
    }
    fn map(self) -> Result<Option<(usize, Self::Entries)>, DecodeError> {
        Ok(match self {
            Value::Map(entries) => Some((entries.len(), entries.iter().map(owned_entry))),
            _ => None,
        })
    }
}

impl<'v> Encodable for BorrowedItem<'v> {
    type Values = core::iter::Map<
        Values<'v>,
        fn(Result<ValueRef<'v>, DecodeError>) -> Result<Self, DecodeError>,
    >;
    type Entries = core::iter::Map<
        Entries<'v>,
        fn(Result<(ValueRef<'v>, ValueRef<'v>), DecodeError>) -> Result<(Self, Self), DecodeError>,
    >;

    fn scalar<W: Write + ?Sized>(
        self,
        out: &mut W,
        floats: FloatEncoding,
    ) -> Result<bool, WriteFault> {
        match self.major() {
            BYTES => {
                let bytes = self
                    .byte_chunks()
                    .expect("validated byte-string major type");
                head::write_head(out, BYTES, bytes.byte_len() as u64)?;
                for chunk in bytes {
                    out.write_all(chunk)?;
                }
            }
            TEXT => {
                let text = self.string_chunks(TEXT).expect("validated text major type");
                head::write_head(out, TEXT, text.byte_len() as u64)?;
                for chunk in text {
                    out.write_all(chunk)?;
                }
            }
            0 | 1 | SIMPLE => {
                let value = if matches!(
                    floats,
                    FloatEncoding::Wide | FloatEncoding::LegacyShortest | FloatEncoding::LegacyWide
                ) {
                    super::StructuralItem::from(self).decode_bitwise()?
                } else {
                    self.decode()?
                };
                return write_scalar(&value, out, floats).map_err(WriteFault::Io);
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
    fn excluded(self, excluded: &[&str]) -> Result<bool, DecodeError> {
        Ok(self.string_chunks(TEXT).is_some_and(|chunks| {
            excluded
                .iter()
                .any(|name| chunks.flatten().copied().eq(name.bytes()))
        }))
    }
    fn tag(self) -> Option<(u64, Self)> {
        BorrowedItem::tag(self)
    }
    fn array(self) -> Result<Option<(usize, Self::Values)>, DecodeError> {
        Ok(ValueRef::Encoded(self).array()?.map(|items| {
            (
                items.len(),
                items.into_iter().map(encoded_value as fn(_) -> _),
            )
        }))
    }
    fn map(self) -> Result<Option<(usize, Self::Entries)>, DecodeError> {
        Ok(ValueRef::Encoded(self).map()?.map(|entries| {
            (
                entries.len(),
                entries.into_iter().map(encoded_entry as fn(_) -> _),
            )
        }))
    }
}

fn encoded_value(
    value: Result<ValueRef<'_>, DecodeError>,
) -> Result<BorrowedItem<'_>, DecodeError> {
    match value? {
        ValueRef::Encoded(value) => Ok(value),
        ValueRef::Owned(_) => unreachable!("an encoded iterator retains encoded children"),
    }
}
fn encoded_entry<'a>(
    entry: Result<(ValueRef<'a>, ValueRef<'a>), DecodeError>,
) -> Result<(BorrowedItem<'a>, BorrowedItem<'a>), DecodeError> {
    let (key, value) = entry?;
    Ok((encoded_value(Ok(key))?, encoded_value(Ok(value))?))
}

enum Job<I: Encodable> {
    Value(I),
    Array(I::Values),
    Map(I::Entries),
    Encoded(Vec<u8>),
}
enum Step<I> {
    Enter(I),
    Exit(I),
}

#[derive(Clone, Copy)]
enum Encoding {
    AsWritten,
    Canonical,
    WideCanonical,
    LegacyCanonical,
    LegacyWideCanonical,
}

#[derive(Default)]
struct KeyBytes {
    bytes: Vec<u8>,
    refusal: Option<TryReserveError>,
}

impl KeyBytes {
    fn scalar<I: Encodable>(
        value: I,
        floats: FloatEncoding,
    ) -> Result<Option<Vec<u8>>, WriteFault> {
        let mut output = Self::default();
        let scalar = value.scalar(&mut output, floats);
        if let Some(cause) = output.refusal {
            return Err(cause.into());
        }
        Ok(scalar?.then_some(output.bytes))
    }
}

impl Write for KeyBytes {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if let Err(cause) = self.bytes.try_reserve(bytes.len()) {
            self.refusal = Some(cause);
            return Err(io::ErrorKind::OutOfMemory.into());
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Sort entries by their already deterministically encoded CBOR keys.
///
/// Ordering is bytewise as required by RFC 8949 §4.2.1. Equal keys retain
/// their input order. This does not validate the supplied encodings.
///
/// # Errors
/// Returns the original index-buffer reservation failure.
pub fn sort_encoded_map_keys<T>(
    entries: &mut [T],
    encoded_key: impl Fn(&T) -> &[u8],
) -> Result<(), TryReserveError> {
    sort_entries(entries, encoded_key)
}

/// Sort entries by a bytewise comparison of their complete encoded CBOR keys.
///
/// Accepts a comparison instead of a slice projection so a caller can keep
/// a key in pieces. Equal keys retain their original order. The comparison
/// must implement the same total byte order as [sort_encoded_map_keys].
///
/// # Errors
/// Returns the original index-buffer reservation failure.
pub fn sort_encoded_map_keys_by<T>(
    entries: &mut [T],
    compare: impl Fn(&T, &T) -> core::cmp::Ordering,
) -> Result<(), TryReserveError> {
    sort_entries_by(entries, compare)
}

/// Order equal encoded keys by their input position. The index array is the only sort scratch.
fn sort_entries<T, K: Ord + ?Sized>(
    entries: &mut [T],
    key: impl Fn(&T) -> &K,
) -> Result<(), TryReserveError> {
    sort_entries_by(entries, |a, b| key(a).cmp(key(b)))
}

fn sort_entries_by<T>(
    entries: &mut [T],
    compare: impl Fn(&T, &T) -> core::cmp::Ordering,
) -> Result<(), TryReserveError> {
    if entries.is_sorted_by(|a, b| !compare(a, b).is_gt()) {
        return Ok(());
    }
    let mut order = Vec::new();
    order.try_reserve_exact(entries.len())?;
    order.extend(0..entries.len());
    order.sort_unstable_by(|&a, &b| compare(&entries[a], &entries[b]).then(a.cmp(&b)));
    // order[destination] is the source. Apply each cycle once.
    for start in 0..order.len() {
        let mut position = start;
        while order[position] != start {
            let next = order[position];
            entries.swap(position, next);
            order[position] = position;
            position = next;
        }
        order[position] = position;
    }
    Ok(())
}

fn canonical_key<I: Encodable>(key: I, floats: FloatEncoding) -> Result<Vec<u8>, WriteFault> {
    if let Some(bytes) = KeyBytes::scalar(key, floats)? {
        Ok(bytes)
    } else {
        canonical_bottom_up(key, floats)
    }
}

fn sorted_entries<I: Encodable>(
    entries: I::Entries,
    excluded: &[&str],
    floats: FloatEncoding,
) -> Result<Vec<(Vec<u8>, I)>, WriteFault> {
    let mut keyed = Vec::new();
    for entry in entries {
        let (key, value) = entry?;
        if !excluded.is_empty() && key.excluded(excluded)? {
            continue;
        }
        push(&mut keyed, (canonical_key(key, floats)?, value))?;
    }
    sort_entries(&mut keyed, |entry| entry.0.as_slice())?;
    Ok(keyed)
}

fn run<I: Encodable, W: Write + ?Sized>(
    mut jobs: Vec<Job<I>>,
    out: &mut W,
    encoding: Encoding,
) -> Result<(), WriteFault> {
    let canonical = !matches!(encoding, Encoding::AsWritten);
    let floats = match encoding {
        Encoding::WideCanonical => FloatEncoding::Wide,
        Encoding::LegacyCanonical => FloatEncoding::LegacyShortest,
        Encoding::LegacyWideCanonical => FloatEncoding::LegacyWide,
        Encoding::AsWritten | Encoding::Canonical => FloatEncoding::Shortest,
    };
    while let Some(job) = jobs.pop() {
        let value = match job {
            Job::Encoded(bytes) => {
                out.write_all(&bytes)?;
                continue;
            }
            Job::Value(value) => value,
            Job::Array(mut items) => {
                let Some(value) = items.next().transpose()? else {
                    continue;
                };
                if items.size_hint().1 != Some(0) {
                    push(&mut jobs, Job::Array(items))?;
                }
                value
            }
            Job::Map(mut entries) => {
                let Some((key, value)) = entries.next().transpose()? else {
                    continue;
                };
                push(&mut jobs, Job::Map(entries))?;
                push(&mut jobs, Job::Value(value))?;
                key
            }
        };
        if value.scalar(out, floats)? {
            continue;
        }
        if let Some((tag, item)) = value.tag() {
            head::write_head(out, TAG, tag)?;
            push(&mut jobs, Job::Value(item))?;
        } else if let Some((len, items)) = value.array()? {
            head::write_head(out, ARRAY, len as u64)?;
            if len != 0 {
                push(&mut jobs, Job::Array(items))?;
            }
        } else if let Some((len, entries)) = value.map()? {
            head::write_head(out, MAP, len as u64)?;
            if canonical {
                for (key, value) in sorted_entries::<I>(entries, &[], floats)?.into_iter().rev() {
                    push(&mut jobs, Job::Value(value))?;
                    push(&mut jobs, Job::Encoded(key))?;
                }
            } else if len != 0 {
                push(&mut jobs, Job::Map(entries))?;
            }
        } else {
            unreachable!("every non-scalar is a tag, array or map");
        }
    }
    Ok(())
}

/// Reuse the largest child buffer. Wrapping a singleton tag or array adds
/// only its header, and joining siblings moves only the smaller encodings.
fn join_children(
    major: u8,
    argument: u64,
    children: &mut [VecDeque<u8>],
) -> Result<VecDeque<u8>, WriteFault> {
    let mut header = [0; 9];
    let mut remaining = &mut header[..];
    head::write_head(&mut remaining, major, argument)?;
    let head_len = 9 - remaining.len();
    let mut bytes = VecDeque::new();
    if let Some((largest, _)) = children
        .iter()
        .enumerate()
        .max_by_key(|(_, child)| child.len())
    {
        bytes = std::mem::take(&mut children[largest]);
        let additional = children.iter().try_fold(head_len, |total, part| {
            total
                .checked_add(part.len())
                .ok_or_else(|| io::Error::other("canonical CBOR key exceeds address space"))
        })?;
        bytes.try_reserve(additional)?;
        for child in children[..largest].iter_mut().rev() {
            for byte in child.drain(..).rev() {
                bytes.push_front(byte);
            }
        }
        for child in &mut children[largest + 1..] {
            bytes.append(child);
        }
    } else {
        bytes.try_reserve(head_len)?;
    }
    for &byte in header[..head_len].iter().rev() {
        bytes.push_front(byte);
    }
    Ok(bytes)
}

fn canonical_bottom_up<I: Encodable>(
    root: I,
    floats: FloatEncoding,
) -> Result<Vec<u8>, WriteFault> {
    let mut steps = Vec::new();
    push(&mut steps, Step::Enter(root))?;
    let mut done: Vec<VecDeque<u8>> = Vec::new();
    while let Some(step) = steps.pop() {
        match step {
            Step::Enter(value) => {
                if let Some(bytes) = KeyBytes::scalar(value, floats)? {
                    push(&mut done, bytes.into())?;
                    continue;
                }
                push(&mut steps, Step::Exit(value))?;
                let first_child = steps.len();
                if let Some((_, item)) = value.tag() {
                    push(&mut steps, Step::Enter(item))?;
                } else if let Some((len, items)) = value.array()? {
                    steps.try_reserve(len)?;
                    for item in items {
                        steps.push(Step::Enter(item?));
                    }
                } else if let Some((len, entries)) = value.map()? {
                    steps.try_reserve(len.saturating_mul(2))?;
                    for entry in entries {
                        let (key, field) = entry?;
                        steps.push(Step::Enter(key));
                        steps.push(Step::Enter(field));
                    }
                } else {
                    unreachable!("every non-scalar is a container");
                }
                steps[first_child..].reverse();
            }
            Step::Exit(value) => {
                let (major, argument, first) = if let Some((tag, _)) = value.tag() {
                    (TAG, tag, done.len() - 1)
                } else if let Some((len, _)) = value.array()? {
                    (ARRAY, len as u64, done.len() - len)
                } else if let Some((len, _)) = value.map()? {
                    let first = done.len() - 2 * len;
                    let (entries, _) = done[first..].as_chunks_mut::<2>();
                    sort_entries(entries, |entry| &entry[0])?;
                    (MAP, len as u64, first)
                } else {
                    unreachable!("only a container is exited");
                };
                let bytes = join_children(major, argument, &mut done[first..])?;
                done.truncate(first);
                push(&mut done, bytes)?;
            }
        }
    }
    Ok(done
        .pop()
        .expect("the root's encoding is assembled last")
        .into())
}

fn owned_io(result: Result<(), WriteFault>) -> io::Result<()> {
    match result {
        Ok(()) => Ok(()),
        Err(WriteFault::Io(error)) => Err(error),
        Err(WriteFault::Allocation(_)) => Err(io::ErrorKind::OutOfMemory.into()),
        Err(WriteFault::Decode(error)) => {
            unreachable!("an owned CBOR traversal cannot decode source bytes: {error}")
        }
    }
}

fn write_map<I: Encodable, W: Write + ?Sized>(
    entries: I::Entries,
    excluded: &[&str],
    key_floats: FloatEncoding,
    value_encoding: Encoding,
    out: &mut W,
) -> Result<(), WriteFault> {
    let sorted = sorted_entries::<I>(entries, excluded, key_floats)?;
    head::write_head(out, MAP, sorted.len() as u64)?;
    let mut jobs = Vec::new();
    jobs.try_reserve_exact(sorted.len().saturating_mul(2))?;
    for (key, value) in sorted.into_iter().rev() {
        jobs.push(Job::Value(value));
        jobs.push(Job::Encoded(key));
    }
    run(jobs, out, value_encoding)
}

fn write_value<W: Write + ?Sized>(
    value: &Value,
    out: &mut W,
    encoding: Encoding,
) -> io::Result<()> {
    let mut jobs = Vec::new();
    push(&mut jobs, Job::Value(value)).map_err(|_| io::ErrorKind::OutOfMemory)?;
    owned_io(run(jobs, out, encoding))
}

/// Write a source-backed map, excluding exactly the named text keys.
///
/// # Errors
/// Requires a map and preserves the original writer or CBOR inspection failure.
pub fn write_canonical_borrowed_map<W: Write + ?Sized>(
    value: BorrowedItem<'_>,
    excluded: &[&str],
    out: &mut W,
) -> Result<(), WriteError> {
    let (_, entries) =
        <BorrowedItem<'_> as Encodable>::map(value)?.ok_or(WriteError::ExpectedMap)?;
    write_map::<BorrowedItem<'_>, W>(
        entries,
        excluded,
        FloatEncoding::Shortest,
        Encoding::Canonical,
        out,
    )
    .map_err(WriteError::from)
}

/// Write a structurally admitted source map, excluding exactly the named text keys.
///
/// Unlike [`write_canonical_borrowed_map`], this path does not require text
/// strings outside the excluded keys to be valid UTF-8. It is used when a
/// format's wire identity covers structurally valid legacy text that its
/// semantic conversion may later refuse.
///
/// # Errors
/// Requires a map and preserves the original writer or CBOR inspection failure.
pub fn write_canonical_structural_map<W: Write + ?Sized>(
    value: super::StructuralItem<'_>,
    excluded: &[&str],
    out: &mut W,
) -> Result<(), WriteError> {
    let value = value.borrowed();
    let (_, entries) =
        <BorrowedItem<'_> as Encodable>::map(value)?.ok_or(WriteError::ExpectedMap)?;
    write_map::<BorrowedItem<'_>, W>(
        entries,
        excluded,
        FloatEncoding::LegacyShortest,
        Encoding::LegacyCanonical,
        out,
    )
    .map_err(WriteError::from)
}

/// Write a structurally admitted source map in the legacy wide-float form.
///
/// # Errors
/// Requires a map and preserves the original writer or CBOR inspection failure.
pub fn write_canonical_structural_map_wide<W: Write + ?Sized>(
    value: super::StructuralItem<'_>,
    excluded: &[&str],
    out: &mut W,
) -> Result<(), WriteError> {
    let value = value.borrowed();
    let (_, entries) =
        <BorrowedItem<'_> as Encodable>::map(value)?.ok_or(WriteError::ExpectedMap)?;
    write_map::<BorrowedItem<'_>, W>(
        entries,
        excluded,
        FloatEncoding::LegacyWide,
        Encoding::LegacyWideCanonical,
        out,
    )
    .map_err(WriteError::from)
}

/// Write `value` to `out` as-is: shortest heads, shortest exact floats,
/// definite lengths, map entries in the order the value holds them.
///
/// # Errors
///
/// The writer's error.
pub fn write<W: Write + ?Sized>(value: &Value, out: &mut W) -> io::Result<()> {
    write_value(value, out, Encoding::AsWritten)
}

/// `value` encoded as-is ([`write`](fn@write)).
pub fn encode(value: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    encode_into(value, &mut out);
    out
}

/// Append `value`, encoded as-is ([`write`](fn@write)), to `out`.
pub fn encode_into(value: &Value, out: &mut Vec<u8>) {
    write(value, out).expect("writing to a Vec cannot fail");
}

/// Write `value` to `out` in RFC 8949 §4.2.1 core deterministic encoding:
/// [`write`](fn@write)'s rules, and every map's entries in the bytewise order of their
/// keys' deterministic encodings (a stable sort).
///
/// # Errors
///
/// The writer's error.
pub fn write_canonical<W: Write + ?Sized>(value: &Value, out: &mut W) -> io::Result<()> {
    write_value(value, out, Encoding::Canonical)
}

/// Write definite lengths, shortest argument heads and bytewise sorted map
/// keys, except that each float uses its exact 64-bit spelling. Use this
/// only for protocols that specify wide floats, not RFC 8949 core
/// deterministic encoding.
///
/// # Errors
/// Returns the writer's error.
pub fn write_canonical_wide<W: Write + ?Sized>(value: &Value, out: &mut W) -> io::Result<()> {
    write_value(value, out, Encoding::WideCanonical)
}

/// Encode an owned value as a canonical map key with exact 64-bit floats.
///
/// # Errors
/// Retains the native cause when encoding the key cannot reserve storage.
pub fn canonical_wide_key(value: &Value) -> Result<Vec<u8>, WriteError> {
    canonical_key(value, FloatEncoding::Wide).map_err(WriteError::from)
}

/// `value` in core deterministic encoding ([`write_canonical`]).
pub fn canonical(value: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    canonical_into(value, &mut out);
    out
}

/// Append `value`, in core deterministic encoding, to `out`.
pub fn canonical_into(value: &Value, out: &mut Vec<u8>) {
    write_canonical(value, out).expect("writing to a Vec cannot fail");
}

/// Write the map of `entries` to `out` in core deterministic encoding,
/// leaving out every entry whose key is a text string named in `excluded`.
///
/// This is the preimage of a content identifier computed over a map minus its
/// own identifier fields, streamed straight into the hasher without building
/// the reduced map.
///
/// # Errors
///
/// The writer's error.
pub fn write_canonical_map<W: Write + ?Sized>(
    entries: &[(Value, Value)],
    excluded: &[&str],
    out: &mut W,
) -> io::Result<()> {
    owned_io(write_map::<&Value, W>(
        entries.iter().map(owned_entry),
        excluded,
        FloatEncoding::Shortest,
        Encoding::Canonical,
        out,
    ))
}

/// How many bytes [`encode`] (equally, [`canonical`]) writes for `value`.
pub fn encoded_len(value: &Value) -> usize {
    struct Count(usize);
    impl Write for Count {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    write(value, &mut count).expect("counting cannot fail");
    count.0
}

#[cfg(test)]
pub(super) fn bottom_up(value: &Value) -> Vec<u8> {
    canonical_bottom_up(value, FloatEncoding::Shortest)
        .expect("an owned key encoder writes only to a Vec")
}
