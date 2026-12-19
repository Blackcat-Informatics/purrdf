// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The R11 admission of a registry three `source_index` frame (P5-23g).
//!
//! A source index states posting groups over an interval of the ordinary
//! frames of its segment. This module judges the content record, the interval
//! order of each family and the posting groups by their local grammar.
//! Deriving the groups from the covered records is a separate step.

use core::num::NonZeroU64;

use purrdf_lex::cbor::head;

use super::{Intervals, code, error};
use crate::v2::MalformedReason;
use crate::v2::fields::Fields;
use crate::v2::working::Working;

/// The `source_index_family` of a typed value index, whose keys are shorter.
pub(super) const TYPED_VALUE: u64 = 6;
/// The greatest `source_index_family` registry version three assigns.
pub(super) const FAMILIES: u64 = 6;
/// The greatest `source_index_revision` registry version three assigns.
const REVISIONS: u64 = 1;
/// The length of a posting key, in bytes, outside the typed value family.
pub(super) const KEY_LENGTH: u64 = 32;
/// The length of a typed value posting key, in bytes.
pub(super) const TYPED_VALUE_KEY_LENGTH: u64 = 17;

/// The key length of a family.
pub(super) const fn key_length(family: u64) -> u64 {
    if family == TYPED_VALUE {
        TYPED_VALUE_KEY_LENGTH
    } else {
        KEY_LENGTH
    }
}

/// Judge a `source_index` frame at ordinary position `position` (P5-23g).
/// A passing frame advances the end of its family in `intervals`.
///
/// # Errors
/// Returns the first violation: the content record, the interval against the
/// segment and its family, then the posting groups in the order of their
/// bytes.
pub(in crate::v2) fn check(
    mut content: Fields<'_>,
    payload: &[u8],
    position: u64,
    registry: NonZeroU64,
    intervals: &mut Intervals,
) -> Result<(), Working> {
    content.record(5)?;
    let at_family = content.offset();
    let family = content.uint()?;
    code(family, FAMILIES, at_family, registry)?;
    let at_revision = content.offset();
    code(content.uint()?, REVISIONS, at_revision, registry)?;
    let at_law = content.offset();
    code(content.uint()?, super::LAWS, at_law, registry)?;
    let at_first = content.offset();
    let first = content.uint()?;
    let at_count = content.offset();
    let count = content.uint()?;
    content.finish()?;
    // Compare by subtraction: `first + count` can exceed the range of a `u64`.
    let Some(room) = position.checked_sub(first) else {
        return Err(error(MalformedReason::OutOfRange, at_first));
    };
    if count == 0 || count > room {
        return Err(error(MalformedReason::OutOfRange, at_count));
    }
    // A later registry's family has no end held, and no meaning to compare.
    let end = usize::try_from(family - 1)
        .ok()
        .and_then(|index| intervals.source_ends.get_mut(index))
        .ok_or_else(|| error(MalformedReason::UnregisteredValue, at_family))?;
    if first < *end {
        return Err(error(MalformedReason::UnorderedOrRepeated, at_first));
    }
    groups(payload, family, (first, first + count))?;
    *end = first + count;
    Ok(())
}

/// The posting groups of a payload over the positions `[interval.0, interval.1)`.
fn groups(payload: &[u8], family: u64, interval: (u64, u64)) -> Result<(), Working> {
    let mut fields = Fields::new(payload);
    let count = fields.array()?;
    let mut previous: Option<(&[u8], u64)> = None;
    for _ in 0..count {
        fields.record(5)?;
        let at_key = fields.offset();
        let key = fields.bytes()?;
        if key.len() as u64 != key_length(family) {
            return Err(error(MalformedReason::WrongLength, at_key));
        }
        let at_position = fields.offset();
        let position = fields.uint()?;
        let at_base = fields.offset();
        let base = fields.uint()?;
        if !(interval.0..interval.1).contains(&position) {
            return Err(error(MalformedReason::OutOfRange, at_position));
        }
        if previous.is_some_and(|last| (key, position) <= last) {
            return Err(error(MalformedReason::UnorderedOrRepeated, at_key));
        }
        previous = Some((key, position));
        let dense = fields.boolean()?;
        if dense {
            bitmap(&mut fields, base, at_base)?;
        } else {
            differences(&mut fields, base, at_base)?;
        }
    }
    fields.finish()?;
    Ok(())
}

/// The encoded length of `value`'s head in bytes.
pub(in crate::v2) fn head_length(value: u64) -> u128 {
    head::head_len(value) as u128
}

/// A sparse group: positive differences, whose running sum stays in a `u64`.
/// The group must not be one a bitmap would encode in fewer bytes.
fn differences(fields: &mut Fields<'_>, base: u64, at_base: usize) -> Result<(), Working> {
    let count = fields.array()?;
    let mut ordinal = base;
    // The encoded length of the list: its head and every difference.
    let mut list = head_length(count);
    for _ in 0..count {
        let at = fields.offset();
        let difference = fields.uint()?;
        if difference == 0 {
            return Err(error(MalformedReason::UnorderedOrRepeated, at));
        }
        ordinal = ordinal
            .checked_add(difference)
            .ok_or_else(|| error(MalformedReason::OutOfRange, at))?;
        list += head_length(difference);
    }
    let span = u128::from(ordinal - base);
    let bytes = span / 8 + 1;
    let bitmap = head_length_wide(bytes) + bytes;
    if bitmap < list {
        return Err(error(MalformedReason::NotDeterministic, at_base));
    }
    Ok(())
}

/// The length of the head of a length that may exceed a `u64`.
pub(in crate::v2) fn head_length_wide(value: u128) -> u128 {
    u64::try_from(value).map_or(9, head_length)
}

/// A dense group: a bitmap with bit zero set and a nonzero last byte, which a
/// list would not encode in fewer or equal bytes.
fn bitmap(fields: &mut Fields<'_>, base: u64, at_base: usize) -> Result<(), Working> {
    let at = fields.offset();
    let bits = fields.bytes()?;
    let (Some(first), Some(last)) = (bits.first(), bits.last()) else {
        return Err(error(MalformedReason::NotDeterministic, at));
    };
    if first & 1 == 0 || *last == 0 {
        return Err(error(MalformedReason::NotDeterministic, at));
    }
    // The highest ordinal is `base + 8 * (length - 1) + (7 - leading zeros)`.
    let top = (bits.len() as u64 - 1) * 8 + u64::from(7 - last.leading_zeros() as u8);
    if base.checked_add(top).is_none() {
        return Err(error(MalformedReason::OutOfRange, at_base));
    }
    // The list the bitmap stands for: a head and one difference per gap.
    let mut ones = 0_u128;
    let mut list = 0_u128;
    let mut previous = 0_u64;
    for (index, byte) in bits.iter().enumerate() {
        for bit in 0..8 {
            if byte >> bit & 1 == 1 {
                let ordinal = index as u64 * 8 + bit;
                if ones > 0 {
                    list += head_length(ordinal - previous);
                }
                previous = ordinal;
                ones += 1;
            }
        }
    }
    let list = list + head_length(u64::try_from(ones - 1).unwrap_or(u64::MAX));
    let bitmap = head_length(bits.len() as u64) + bits.len() as u128;
    if bitmap >= list {
        return Err(error(MalformedReason::NotDeterministic, at));
    }
    Ok(())
}
