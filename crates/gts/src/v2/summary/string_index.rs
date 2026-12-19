// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The R11 admission of a registry three `string_index` frame (P5-23d).
//!
//! A string index states a filter over the byte keys of one unit occurrence.
//! This module judges the content record and the decoded payload by their
//! local grammar and holds the order of the frames of a segment. Comparing the
//! filter with the unit it names is a separate step.

use core::num::NonZeroU64;

use super::{Intervals, code, error};
use crate::v2::MalformedReason;
use crate::v2::fields::Fields;
use crate::v2::working::Working;

/// The `string_index_scheme` code of `binary_fuse16_w11`.
pub(super) const BINARY_FUSE16_W11: u64 = 1;
/// The fewest and most slots of one segment of a filter, a power of two.
pub(super) const SEGMENT_LENGTH: (u64, u64) = (4, 262_144);
/// The most a filter's slot count can reach, in slots.
const SLOTS: u64 = (1 << 32) - 1;

/// The key of a string index in segment order: the target position, then the
/// member with an absent member first.
pub(super) type Order = (u64, Option<u64>);

/// Judge a `string_index` frame (P5-23d) over its content record and verified
/// decoded payload. A passing frame advances the order of `intervals`.
///
/// # Errors
/// Returns the first violation: the content values in field order, the
/// payload grammar and then the order against the last admitted frame.
pub(in crate::v2) fn check(
    mut content: Fields<'_>,
    payload: &[u8],
    registry: NonZeroU64,
    intervals: &mut Intervals,
) -> Result<(), Working> {
    content.record(6)?;
    let at_target = content.offset();
    let target = content.uint()?;
    let member = content.option(Fields::uint)?;
    content.record(2)?;
    let at_algorithm = content.offset();
    code(
        content.uint()?,
        crate::v2::BLAKE3_256,
        at_algorithm,
        registry,
    )?;
    content.bytes_with_length(
        crate::v2::DIGEST_LENGTH as u64,
        MalformedReason::WrongLength,
    )?;
    content.uint()?;
    let at_scheme = content.offset();
    code(content.uint()?, BINARY_FUSE16_W11, at_scheme, registry)?;
    let at_law = content.offset();
    code(content.uint()?, super::LAWS, at_law, registry)?;
    content.finish()?;
    filter(payload)?;
    let order: Order = (target, member);
    if intervals.string_order.is_some_and(|last| order <= last) {
        return Err(error(MalformedReason::UnorderedOrRepeated, at_target));
    }
    intervals.string_order = Some(order);
    Ok(())
}

/// The payload grammar: `[seed, segment_length, segment_count, fingerprints]`.
fn filter(payload: &[u8]) -> Result<(), Working> {
    let mut fields = Fields::new(payload);
    fields.record(4)?;
    fields.uint()?;
    let at_length = fields.offset();
    let length = fields.uint()?;
    if !length.is_power_of_two() || !(SEGMENT_LENGTH.0..=SEGMENT_LENGTH.1).contains(&length) {
        return Err(error(MalformedReason::OutOfRange, at_length));
    }
    let at_count = fields.offset();
    let count = fields.uint()?;
    // Compare by division: the slot count is `(count + 2) * length`.
    if count == 0 || count > SLOTS / length - 2 {
        return Err(error(MalformedReason::OutOfRange, at_count));
    }
    // Both factors are bounded above, so the product is below `2^33`.
    let expected = 2 * (count + 2) * length;
    fields.bytes_with_length(expected, MalformedReason::WrongLength)?;
    fields.finish()?;
    Ok(())
}
