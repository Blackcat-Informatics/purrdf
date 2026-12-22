// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Checked reads and masked writes over a state image.

use purrdf_lex::allocation::{Memory, Resident, StorageError};

use super::bits;
use super::compile::{Access, FieldRef, Kind, Layout, RecordRef, fits, for_each_span};
use super::{AccessError, Pin, SharedLayout, Value};

/// The caller's identifier of one state instance.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct InstanceId(pub [u8; 16]);

/// One instance under one layout. The sequence advances whenever the
/// instance moves to another schema or layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Epoch {
    /// The instance.
    pub instance: InstanceId,
    /// The layout sequence of the instance.
    pub sequence: u64,
}

/// The fields a relayout carried, initialized or dropped, by identifier.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct RelayoutReport {
    /// Fields present in both layouts with one domain; their values moved.
    pub carried: Vec<u32>,
    /// Fields new in the target layout; they start absent or zero.
    pub initialized: Vec<u32>,
    /// Fields of the source layout the target layout no longer declares.
    pub dropped: Vec<u32>,
}

/// A byte image read and written through its layout.
///
/// The image owns or borrows its bytes. Writes need mutable bytes; reads need
/// only a borrow, so a reader can open an image over shared storage.
#[derive(Debug)]
pub struct StateImage<B = Vec<u8>> {
    layout: SharedLayout,
    epoch: Epoch,
    bytes: B,
}

/// Writes staged against one epoch of one layout and applied together.
#[derive(Debug)]
pub struct Patch<'v> {
    layout: SharedLayout,
    epoch: Epoch,
    writes: Vec<Staged<'v>>,
}

#[derive(Debug)]
struct Staged<'v> {
    slot: u32,
    index: u64,
    value: Option<Encoded<'v>>,
}

/// A value checked against its field.
#[derive(Clone, Copy, Debug)]
enum Encoded<'v> {
    Bits(u64),
    Bytes(&'v [u8]),
}

const fn signed_fits(value: i64, bits: u8) -> bool {
    if bits >= 64 {
        return true;
    }
    let half = 1_i64 << (bits - 1);
    value >= -half && value < half
}

const fn low_bits(value: i64, bits: u8) -> u64 {
    value.cast_unsigned() & (u64::MAX >> (64 - bits))
}

const fn extend(raw: u64, bits: u8) -> i64 {
    let shift = 64 - bits;
    (raw << shift).cast_signed() >> shift
}

fn outside(access: &Access, index: u64) -> AccessError {
    AccessError::IndexOutOfRange {
        field: access.id,
        index,
        count: access.count,
    }
}

fn mismatch(access: &Access) -> AccessError {
    AccessError::KindMismatch {
        field: access.id,
        kind: access.kind.name(),
    }
}

fn encode<'v>(
    layout: &Layout,
    access: &Access,
    value: Value<'v>,
) -> Result<Encoded<'v>, AccessError> {
    let field = access.id;
    let overflow = |value: i128, bits| AccessError::Overflow { field, value, bits };
    Ok(match (access.kind, value) {
        (Kind::Presence, _) => return Err(AccessError::PresenceManaged { field }),
        (Kind::Unsigned { bits }, Value::Unsigned(value)) => {
            if !fits(value, bits) {
                return Err(overflow(i128::from(value), bits));
            }
            Encoded::Bits(value)
        }
        (Kind::Signed { bits }, Value::Signed(value)) => {
            if !signed_fits(value, bits) {
                return Err(overflow(i128::from(value), bits));
            }
            Encoded::Bits(low_bits(value, bits))
        }
        (Kind::Scaled { bits, signed, .. }, Value::Scaled(count)) => {
            if signed {
                match i64::try_from(count) {
                    Ok(value) if signed_fits(value, bits) => Encoded::Bits(low_bits(value, bits)),
                    _ => return Err(overflow(count, bits)),
                }
            } else {
                match u64::try_from(count) {
                    Ok(value) if fits(value, bits) => Encoded::Bits(value),
                    _ => return Err(overflow(count, bits)),
                }
            }
        }
        (Kind::Boolean, Value::Boolean(value)) => Encoded::Bits(u64::from(value)),
        (Kind::Enum { .. }, Value::Enum(code)) => {
            if layout
                .entries(access)
                .binary_search_by_key(&code, |entry| entry.code)
                .is_err()
            {
                return Err(AccessError::InvalidEnum { field, code });
            }
            Encoded::Bits(code)
        }
        (Kind::Bytes { length }, Value::Bytes(bytes)) => {
            if bytes.len() != length as usize {
                return Err(AccessError::BytesLength {
                    field,
                    expected: length,
                    actual: bytes.len(),
                });
            }
            Encoded::Bytes(bytes)
        }
        (Kind::Reference { .. }, Value::Reference(reference)) => {
            let len = layout.table(access).len() as u64;
            if reference >= len {
                return Err(AccessError::BadReference {
                    field,
                    reference,
                    len,
                });
            }
            Encoded::Bits(reference)
        }
        _ => return Err(mismatch(access)),
    })
}

fn decode<'s>(
    layout: &Layout,
    access: &Access,
    bytes: &'s [u8],
    index: u64,
    bit: u64,
) -> Result<Value<'s>, AccessError> {
    if let Kind::Bytes { length } = access.kind {
        return bits::byte_range(bit, length)
            .and_then(|range| bytes.get(range))
            .map(Value::Bytes)
            .ok_or_else(|| outside(access, index));
    }
    let raw = bits::load_ordered(bytes, bit, access.width, access.big_endian)
        .ok_or_else(|| outside(access, index))?;
    let invalid = |reason| AccessError::InvalidStored {
        field: access.id,
        index,
        reason,
    };
    Ok(match access.kind {
        Kind::Unsigned { .. } => Value::Unsigned(raw),
        Kind::Signed { bits } => Value::Signed(extend(raw, bits)),
        Kind::Scaled { bits, signed, .. } => Value::Scaled(if signed {
            i128::from(extend(raw, bits))
        } else {
            i128::from(raw)
        }),
        Kind::Boolean | Kind::Presence => Value::Boolean(raw != 0),
        Kind::Enum { .. } => {
            if layout
                .entries(access)
                .binary_search_by_key(&raw, |entry| entry.code)
                .is_err()
            {
                return Err(invalid("the stored code is not in the dictionary"));
            }
            Value::Enum(raw)
        }
        Kind::Reference { .. } => {
            if raw >= layout.table(access).len() as u64 {
                return Err(invalid("the stored reference is past the table"));
            }
            Value::Reference(raw)
        }
        Kind::Bytes { .. } => return Err(mismatch(access)),
    })
}

impl Layout {
    /// Decode one element from its exact byte range and the byte containing
    /// its optional presence bit. Supply the bytes identified by the compiled
    /// spans from one immutable image. Validate the origin and integrity of
    /// both ranges independently. Adjacent bits do not enter the result.
    ///
    /// # Errors
    /// Reject a stale field, an invalid element index, a different extent,
    /// missing or extra presence data, nonzero absent bits or an invalid
    /// stored value. No other part of the image is validated.
    pub fn read_parts<'a>(
        &self,
        field: FieldRef,
        index: u64,
        bytes: &'a [u8],
        presence: Option<u8>,
    ) -> Result<Option<Value<'a>>, AccessError> {
        let access = self.access(field)?;
        let offset = access.element(index)?;
        let bit = offset % 8;
        let end = bit + u64::from(access.width);
        if bytes.len() as u64 != end.div_ceil(8) {
            return Err(outside(access, index));
        }
        match (access.presence, presence) {
            (Some(slot), Some(byte)) => {
                let flag = self.access(self.slot_ref(slot))?.element(index)?;
                if byte & (1 << (flag % 8)) == 0 {
                    return absent(bytes, bit, end, offset - bit);
                }
            }
            (None, None) => {}
            _ => return Err(mismatch(access)),
        }
        decode(self, access, bytes, index, bit).map(Some)
    }
}

fn absent(bytes: &[u8], bit: u64, end: u64, origin: u64) -> Result<Option<Value<'_>>, AccessError> {
    match bits::first_set(bytes, bit, end) {
        Some(set) => Err(AccessError::Noncanonical { bit: origin + set }),
        None => Ok(None),
    }
}

/// Store a checked value, or zero for absence, without touching other bits.
fn store(
    bytes: &mut [u8],
    access: &Access,
    index: u64,
    bit: u64,
    value: Option<Encoded<'_>>,
) -> Result<(), AccessError> {
    let stored = match (access.kind, value) {
        (Kind::Bytes { length }, value) => bits::byte_range(bit, length)
            .and_then(|range| bytes.get_mut(range))
            .map(|target| match value {
                Some(Encoded::Bytes(source)) if source.len() == target.len() => {
                    target.copy_from_slice(source);
                }
                _ => target.fill(0),
            }),
        (_, Some(Encoded::Bits(raw))) => {
            bits::store_ordered(bytes, bit, access.width, access.big_endian, raw)
        }
        (_, _) => bits::store(bytes, bit, access.width, 0),
    };
    stored.ok_or_else(|| outside(access, index))
}

/// Check a write of `value` to element `index` of `access`.
fn check_write<'v>(
    layout: &Layout,
    access: &Access,
    index: u64,
    value: Option<Value<'v>>,
) -> Result<Option<Encoded<'v>>, AccessError> {
    access.element(index)?;
    if access.kind == Kind::Presence {
        return Err(AccessError::PresenceManaged { field: access.id });
    }
    match value {
        Some(value) => encode(layout, access, value).map(Some),
        None if access.presence.is_some() => Ok(None),
        None => Err(AccessError::NotOptional { field: access.id }),
    }
}

impl StateImage<Vec<u8>> {
    /// Allocate a canonical image: every bit zero, every governed element
    /// absent, at sequence zero of the instance.
    ///
    /// # Errors
    /// Returns a storage refusal.
    pub fn new(layout: SharedLayout, instance: InstanceId) -> Result<Self, AccessError> {
        let mut bytes = Vec::new();
        Memory::new(&mut Resident).reserve(&mut bytes, layout.size())?;
        bytes.resize(layout.size(), 0);
        Ok(Self {
            layout,
            epoch: Epoch {
                instance,
                sequence: 0,
            },
            bytes,
        })
    }
}

impl<B: AsRef<[u8]>> StateImage<B> {
    /// Open existing bytes under a layout and epoch. The bytes must be
    /// canonical: the layout's size, zero padding, zero absent elements and
    /// only admitted enum codes and references.
    ///
    /// # Errors
    /// Returns [`AccessError::ImageSize`], [`AccessError::Noncanonical`] or
    /// [`AccessError::InvalidStored`] for bytes that do not satisfy the
    /// layout. Returns [`AccessError::Storage`] when the span walk
    /// cannot allocate its cursors.
    pub fn open(layout: SharedLayout, epoch: Epoch, bytes: B) -> Result<Self, AccessError> {
        let image = bytes.as_ref();
        if image.len() != layout.size() {
            return Err(AccessError::ImageSize {
                expected: layout.size(),
                actual: image.len(),
            });
        }
        let mut gap_from = 0;
        for_each_span(&layout.runs, |start, end, _, covered| {
            if let Some(bit) = bits::first_set(image, gap_from, start) {
                return Err(AccessError::Noncanonical { bit });
            }
            gap_from = covered.map_or(end, |(covered_end, _)| covered_end.max(end));
            Ok(())
        })?;
        if let Some(bit) = bits::first_set(image, gap_from, layout.size_bits()) {
            return Err(AccessError::Noncanonical { bit });
        }
        let opened = Self {
            layout,
            epoch,
            bytes,
        };
        for slot in 0..opened.layout.accesses.len() {
            let field = opened
                .layout
                .slot_ref(u32::try_from(slot).unwrap_or(u32::MAX));
            let access = opened.layout.access(field)?;
            // Only a stored code or reference outside its table, or a bit set
            // in an absent element, can fail a read. The gap and padding check
            // above covers every other bit, so a dense array of any other kind
            // costs nothing per element.
            if access.presence.is_none()
                && !matches!(access.kind, Kind::Enum { .. } | Kind::Reference { .. })
            {
                continue;
            }
            for index in 0..access.count {
                opened.read(field, index)?;
            }
        }
        Ok(opened)
    }

    /// The shared immutable descriptor.
    pub const fn layout(&self) -> &SharedLayout {
        &self.layout
    }

    /// The instance and layout sequence.
    pub const fn epoch(&self) -> Epoch {
        self.epoch
    }

    /// The image bytes.
    pub fn as_bytes(&self) -> &[u8] {
        self.bytes.as_ref()
    }

    /// Release the image bytes.
    pub fn into_bytes(self) -> B {
        self.bytes
    }

    /// Read one element. A governed element whose presence bit is clear reads
    /// as `None`; every other element reads as its value.
    ///
    /// # Errors
    /// Returns a stale handle, an index past the count, a set bit in an
    /// absent element or a stored code the layout does not admit.
    pub fn read(&self, field: FieldRef, index: u64) -> Result<Option<Value<'_>>, AccessError> {
        let access = self.layout.access(field)?;
        let bit = access.element(index)?;
        let bytes = self.bytes.as_ref();
        if let Some(presence) = access.presence {
            let presence = self.layout.access(self.layout.slot_ref(presence))?;
            let flag = bits::load(bytes, presence.element(index)?, 1)
                .ok_or_else(|| outside(presence, index))?;
            if flag == 0 {
                let width = u64::from(access.width);
                return absent(bytes, bit, bit + width, 0);
            }
        }
        decode(&self.layout, access, bytes, index, bit).map(Some)
    }

    /// Read consecutive elements of an unsigned field without a presence map.
    ///
    /// # Errors
    /// Returns a stale handle, a range past the count, a field of another
    /// kind or a governed field.
    pub fn read_unsigned(
        &self,
        field: FieldRef,
        start: u64,
        out: &mut [u64],
    ) -> Result<(), AccessError> {
        let access = bulk(&self.layout, field, start, out.len())?;
        let Kind::Unsigned { .. } = access.kind else {
            return Err(mismatch(access));
        };
        if let Some(range) = column(access, start, out.len())
            && let Some(bytes) = self.bytes.as_ref().get(range)
        {
            load_unsigned(bytes, out, access);
            return Ok(());
        }
        for (index, slot) in (start..).zip(out.iter_mut()) {
            *slot = bits::load_ordered(
                self.bytes.as_ref(),
                access.element(index)?,
                access.width,
                access.big_endian,
            )
            .ok_or_else(|| outside(access, index))?;
        }
        Ok(())
    }

    /// Read consecutive elements of a signed field without a presence map.
    ///
    /// # Errors
    /// Returns a stale handle, a range past the count, a field of another
    /// kind or a governed field.
    pub fn read_signed(
        &self,
        field: FieldRef,
        start: u64,
        out: &mut [i64],
    ) -> Result<(), AccessError> {
        let access = bulk(&self.layout, field, start, out.len())?;
        let Kind::Signed { bits } = access.kind else {
            return Err(mismatch(access));
        };
        if let Some(range) = column(access, start, out.len())
            && let Some(bytes) = self.bytes.as_ref().get(range)
        {
            load_signed(bytes, out, access);
            return Ok(());
        }
        for (index, slot) in (start..).zip(out.iter_mut()) {
            let raw = bits::load_ordered(
                self.bytes.as_ref(),
                access.element(index)?,
                access.width,
                access.big_endian,
            )
            .ok_or_else(|| outside(access, index))?;
            *slot = extend(raw, bits);
        }
        Ok(())
    }

    /// Read element `index` of every record member, in member order.
    ///
    /// # Errors
    /// Returns a stale handle, a wrong output length or the first member's
    /// read refusal.
    pub fn read_record<'s>(
        &'s self,
        record: RecordRef,
        index: u64,
        out: &mut [Option<Value<'s>>],
    ) -> Result<(), AccessError> {
        let members = self.layout.record_slots(record)?;
        if members.len() != out.len() {
            return Err(AccessError::RecordArity {
                record: self.layout.record_id(record),
                expected: members.len(),
                actual: out.len(),
            });
        }
        for (slot, value) in members.iter().zip(out.iter_mut()) {
            *value = self.read(self.layout.slot_ref(*slot), index)?;
        }
        Ok(())
    }

    /// Start a patch bound to this image's layout and epoch.
    ///
    /// # Errors
    /// Returns a storage refusal if the shared owner count is exhausted.
    pub fn patch<'v>(&self) -> Result<Patch<'v>, AccessError> {
        Ok(Patch {
            layout: self
                .layout
                .try_clone()
                .map_err(|_| StorageError::SizeOverflow)?,
            epoch: self.epoch,
            writes: Vec::new(),
        })
    }

    /// Move the instance to another layout at the next epoch. Fields that
    /// keep their identifier and domain carry their values, up to the smaller
    /// element count. Fields only the target declares start absent or zero.
    ///
    /// # Errors
    /// Returns [`AccessError::Incompatible`] when one identifier changes its
    /// kind, dictionary or table, an exhausted epoch sequence or a storage
    /// refusal. The source image is unchanged.
    pub fn relayout(
        &self,
        target: &SharedLayout,
    ) -> Result<(StateImage<Vec<u8>>, RelayoutReport), AccessError> {
        let sequence = self
            .epoch
            .sequence
            .checked_add(1)
            .ok_or(AccessError::Storage(StorageError::SizeOverflow))?;
        let mut next = StateImage::new(
            target.try_clone().map_err(|_| StorageError::SizeOverflow)?,
            self.epoch.instance,
        )?;
        next.epoch.sequence = sequence;
        let mut report = RelayoutReport::default();
        let mut resident = Resident;
        let mut memory = Memory::new(&mut resident);
        for access in &target.accesses {
            if access.kind == Kind::Presence {
                continue;
            }
            let Ok(old_field) = self.layout.field(access.id) else {
                memory.push(&mut report.initialized, access.id)?;
                continue;
            };
            let old = self.layout.access(old_field)?;
            let same_domain = old.kind == access.kind
                && old.presence.is_some() == access.presence.is_some()
                && self.layout.entries(old) == target.entries(access)
                && self.layout.table(old) == target.table(access)
                && old.unit == access.unit;
            if !same_domain {
                return Err(AccessError::Incompatible { field: access.id });
            }
            let new_field = target.field(access.id)?;
            for index in 0..old.count.min(access.count) {
                let value = self.read(old_field, index)?;
                let encoded = check_write(target, access, index, value)?;
                next.store_checked(new_field, index, encoded)?;
            }
            memory.push(&mut report.carried, access.id)?;
        }
        for access in &self.layout.accesses {
            if access.kind != Kind::Presence && target.field(access.id).is_err() {
                memory.push(&mut report.dropped, access.id)?;
            }
        }
        Ok((next, report))
    }
}

// After bulk validation, a packed byte-aligned column can be converted as
// fixed-size lanes. Keep stride, width and endian dispatch outside the loop
// so LLVM can vectorize widening, narrowing and byte swaps on each target.
fn column(access: &Access, start: u64, count: usize) -> Option<std::ops::Range<usize>> {
    if access.stride != u64::from(access.width)
        || !access.offset.is_multiple_of(8)
        || !matches!(access.width, 8 | 16 | 32 | 64)
        || count == 0
    {
        return None;
    }
    let first = usize::try_from(access.element(start).ok()? / 8).ok()?;
    let length = count.checked_mul(access.width as usize / 8)?;
    Some(first..first.checked_add(length)?)
}

macro_rules! column_access {
    ($load:ident, $store:ident, $wide:ty, $($width:literal => $lane:ty),+) => {
        fn $load(bytes: &[u8], out: &mut [$wide], access: &Access) {
            match access.width {
                $($width => {
                    let (words, _) = bytes.as_chunks::<{size_of::<$lane>()}>();
                    if access.big_endian {
                        for (dst, word) in out.iter_mut().zip(words) {
                            *dst = <$wide>::from(<$lane>::from_be_bytes(*word));
                        }
                    } else {
                        for (dst, word) in out.iter_mut().zip(words) {
                            *dst = <$wide>::from(<$lane>::from_le_bytes(*word));
                        }
                    }
                })+
                _ => unreachable!("column accepts only native byte widths"),
            }
        }

        #[allow(clippy::cast_possible_truncation, reason = "bulk writes validate every value before narrowing")]
        fn $store(bytes: &mut [u8], values: &[$wide], access: &Access) {
            match access.width {
                $($width => {
                    let (words, _) = bytes.as_chunks_mut::<{size_of::<$lane>()}>();
                    if access.big_endian {
                        for (dst, &value) in words.iter_mut().zip(values) {
                            *dst = (value as $lane).to_be_bytes();
                        }
                    } else {
                        for (dst, &value) in words.iter_mut().zip(values) {
                            *dst = (value as $lane).to_le_bytes();
                        }
                    }
                })+
                _ => unreachable!("column accepts only native byte widths"),
            }
        }
    };
}

column_access!(load_unsigned, store_unsigned, u64, 8 => u8, 16 => u16, 32 => u32, 64 => u64);
column_access!(load_signed, store_signed, i64, 8 => i8, 16 => i16, 32 => i32, 64 => i64);

/// Resolve a run of elements of a field without a presence map.
fn bulk(layout: &Layout, field: FieldRef, start: u64, len: usize) -> Result<&Access, AccessError> {
    let access = layout.access(field)?;
    if access.presence.is_some() {
        return Err(AccessError::Governed { field: access.id });
    }
    access.run(start, len)?;
    Ok(access)
}

/// Store a checked element and its presence bit. The handle was resolved
/// against `layout`, so only the element index remains to check.
fn put(
    layout: &Layout,
    bytes: &mut [u8],
    access: &Access,
    index: u64,
    value: Option<Encoded<'_>>,
) -> Result<(), AccessError> {
    let bit = access.element(index)?;
    store(bytes, access, index, bit, value)?;
    if let Some(presence) = access.presence {
        let presence = layout
            .accesses
            .get(presence as usize)
            .ok_or_else(|| outside(access, index))?;
        bits::store(
            bytes,
            presence.element(index)?,
            1,
            u64::from(value.is_some()),
        )
        .ok_or_else(|| outside(presence, index))?;
    }
    Ok(())
}

impl<B: AsRef<[u8]> + AsMut<[u8]>> StateImage<B> {
    /// Store a checked element and its presence bit.
    fn store_checked(
        &mut self,
        field: FieldRef,
        index: u64,
        value: Option<Encoded<'_>>,
    ) -> Result<(), AccessError> {
        let access = self.layout.access(field)?;
        put(&self.layout, self.bytes.as_mut(), access, index, value)
    }

    /// Write one element. `None` marks a governed element absent and zeroes
    /// its value bits. Only the element's span and its presence bit change.
    ///
    /// # Errors
    /// Returns a stale handle, an index past the count, a value of another
    /// kind, an integer that does not fit, a code outside the dictionary, a
    /// reference past the table, a byte string of the wrong length, absence
    /// for a field without a presence map or a direct write to a presence
    /// map. A refused write changes no byte.
    pub fn write(
        &mut self,
        field: FieldRef,
        index: u64,
        value: Option<Value<'_>>,
    ) -> Result<(), AccessError> {
        let access = self.layout.access(field)?;
        let encoded = check_write(&self.layout, access, index, value)?;
        put(&self.layout, self.bytes.as_mut(), access, index, encoded)
    }

    /// Write consecutive elements of an unsigned field without a presence
    /// map. Every value is checked before the first byte changes.
    ///
    /// # Errors
    /// Returns a stale handle, a range past the count, a field of another
    /// kind, a governed field or the first value that does not fit.
    pub fn write_unsigned(
        &mut self,
        field: FieldRef,
        start: u64,
        values: &[u64],
    ) -> Result<(), AccessError> {
        let access = bulk(&self.layout, field, start, values.len())?;
        let Kind::Unsigned { bits } = access.kind else {
            return Err(mismatch(access));
        };
        if bits != 64
            && !fits(values.iter().fold(0, |bits, &value| bits | value), bits)
            && let Some(value) = values.iter().find(|value| !fits(**value, bits))
        {
            return Err(AccessError::Overflow {
                field: access.id,
                value: i128::from(*value),
                bits,
            });
        }
        let bytes = self.bytes.as_mut();
        if let Some(range) = column(access, start, values.len())
            && let Some(column) = bytes.get_mut(range)
        {
            store_unsigned(column, values, access);
            return Ok(());
        }
        for (index, value) in (start..).zip(values) {
            put(
                &self.layout,
                bytes,
                access,
                index,
                Some(Encoded::Bits(*value)),
            )?;
        }
        Ok(())
    }

    /// Write consecutive elements of a signed field without a presence map.
    /// Every value is checked before the first byte changes.
    ///
    /// # Errors
    /// Returns a stale handle, a range past the count, a field of another
    /// kind, a governed field or the first value that does not fit.
    pub fn write_signed(
        &mut self,
        field: FieldRef,
        start: u64,
        values: &[i64],
    ) -> Result<(), AccessError> {
        let access = bulk(&self.layout, field, start, values.len())?;
        let Kind::Signed { bits } = access.kind else {
            return Err(mismatch(access));
        };
        // Complement negative lanes so every valid value has zero bits
        // from the sign position upwards. Only a failed reduction needs
        // a second pass to identify the first offending operand.
        if bits != 64
            && !signed_fits(
                values.iter().fold(0, |mask, &n| mask | (n ^ (n >> 63))),
                bits,
            )
            && let Some(value) = values.iter().find(|value| !signed_fits(**value, bits))
        {
            return Err(AccessError::Overflow {
                field: access.id,
                value: i128::from(*value),
                bits,
            });
        }
        let bytes = self.bytes.as_mut();
        if let Some(range) = column(access, start, values.len())
            && let Some(column) = bytes.get_mut(range)
        {
            store_signed(column, values, access);
            return Ok(());
        }
        for (index, value) in (start..).zip(values) {
            let raw = Encoded::Bits(low_bits(*value, bits));
            put(&self.layout, bytes, access, index, Some(raw))?;
        }
        Ok(())
    }

    /// Write element `index` of every record member, in member order. Every
    /// member is checked before the first byte changes.
    ///
    /// # Errors
    /// Returns a stale handle, a wrong value count or the first member's
    /// write refusal.
    pub fn write_record(
        &mut self,
        record: RecordRef,
        index: u64,
        values: &[Option<Value<'_>>],
    ) -> Result<(), AccessError> {
        let layout = &self.layout;
        let members = layout.record_slots(record)?;
        if members.len() != values.len() {
            return Err(AccessError::RecordArity {
                record: layout.record_id(record),
                expected: members.len(),
                actual: values.len(),
            });
        }
        let mut checked = Vec::new();
        Memory::new(&mut Resident).reserve(&mut checked, members.len())?;
        for (slot, value) in members.iter().zip(values) {
            let access = layout.access(layout.slot_ref(*slot))?;
            checked.push((access, check_write(layout, access, index, *value)?));
        }
        let bytes = self.bytes.as_mut();
        for (access, value) in checked {
            put(layout, bytes, access, index, value)?;
        }
        Ok(())
    }

    /// Apply every staged write of a patch. The patch must have been staged
    /// against this image's layout and epoch.
    ///
    /// # Errors
    /// Returns [`AccessError::StaleLayout`] or [`AccessError::StaleEpoch`]
    /// before any byte changes.
    pub fn apply(&mut self, patch: &Patch<'_>) -> Result<(), AccessError> {
        self.layout.check(patch.layout.pins().layout)?;
        if patch.epoch != self.epoch {
            return Err(AccessError::StaleEpoch {
                expected: patch.epoch,
                actual: self.epoch,
            });
        }
        let bytes = self.bytes.as_mut();
        for staged in &patch.writes {
            let access = self.layout.access(self.layout.slot_ref(staged.slot))?;
            put(&self.layout, bytes, access, staged.index, staged.value)?;
        }
        Ok(())
    }
}

impl<'v> Patch<'v> {
    /// Stage a write. It is checked now against the patch's layout, so
    /// [`StateImage::apply`] cannot refuse it later.
    ///
    /// # Errors
    /// Returns the refusal [`StateImage::write`] would return.
    pub fn set(
        &mut self,
        field: FieldRef,
        index: u64,
        value: Option<Value<'v>>,
    ) -> Result<(), AccessError> {
        let access = self.layout.access(field)?;
        let value = check_write(&self.layout, access, index, value)?;
        Resident::push(
            &mut self.writes,
            Staged {
                slot: field.slot,
                index,
                value,
            },
        )?;
        Ok(())
    }

    /// The layout pin the patch is bound to.
    #[must_use]
    pub fn layout(&self) -> Pin {
        self.layout.pins().layout
    }

    /// The epoch the patch is bound to.
    #[must_use]
    pub const fn epoch(&self) -> Epoch {
        self.epoch
    }

    /// The number of staged writes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.writes.len()
    }

    /// Whether nothing is staged.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.writes.is_empty()
    }
}
