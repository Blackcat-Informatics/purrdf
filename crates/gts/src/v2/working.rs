// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The content-phase checks of the two working-state frame types a
//! registry three reader admits: the fixed `state_page` slot and the inert
//! `executable` descriptor.
//!
//! A generic read never selects a page, opens a slot, resolves a pin or
//! runs a guest. These checks judge only the local values of the content
//! record and, for a descriptor, the local grammar of its payload record.
//! Asset, schema, release, protection, placement, authorization and runtime
//! checks belong to the explicit operation that uses the frame.
//!
//! A violation is a [`WireError`] whose reason is `inconsistent_counts` for
//! unequal lengths, `unordered_or_repeated` for order or uniqueness,
//! `out_of_range` for bounds and revision, and `forbidden_combination` for
//! every other local violation, and `unregistered_value` for a pin algorithm
//! that no version assigns. The offset is that of the first offending
//! value in the frame.

use core::num::NonZeroU64;

use super::fields::Fields;
use super::{DIGEST_LENGTH, MalformedReason, REGISTRY_VERSION, WireError};

/// The greatest page revision a registry three reader supports.
const PAGE_REVISIONS: u64 = 2;
/// The only descriptor revision a registry three reader supports.
const DESCRIPTOR_REVISION: u64 = 1;
/// The coordinates of one bank run from zero through this value.
const LAST_COORDINATE: u64 = 4096;
/// The shortest and longest fixed slot, in bytes.
const SLOT_LENGTHS: (u64, u64) = (9, 65872);
/// The P4 algorithm of a pin.
const PIN_ALGORITHM: u64 = 1;
/// The longest label, in bytes.
pub(super) const LABEL_LIMIT: usize = 255;
/// The longest IRI, in bytes.
pub(super) const IRI_LIMIT: usize = 4096;
/// The most members of one list or set.
pub(super) const MEMBER_LIMIT: u64 = 1024;
/// The longest byte string a parameter can have, in bytes.
pub(super) const BYTE_STRING_LIMIT: u64 = 65536;
/// The number of fields in a descriptor record.
const DESCRIPTOR_FIELDS: u64 = 15;
/// The number of ceilings in the limits record.
const LIMIT_CEILINGS: u64 = 5;

fn error(reason: MalformedReason, offset: usize) -> WireError {
    WireError::new(reason, offset)
}

/// Whether `revision` lies above the range this reader supports in a
/// segment of a later registry, which leaves the frame to the rule for
/// values a later registry assigns.
fn later_revision(revision: u64, greatest: u64, registry: NonZeroU64) -> bool {
    revision > greatest && registry.get() > REGISTRY_VERSION
}

/// The outcome of a working-state check that is not a pass.
#[derive(Debug)]
pub(super) enum Working {
    /// A violation of the registry's own grammar or bounds.
    Malformed(WireError),
    /// A revision a later registry assigns, at this frame offset: the frame
    /// is a frame of unknown type (P2-62).
    Later(usize),
}

thin_rust_error::variant_from!(Working { Malformed(WireError) });

/// Judge the content record of a `state_page` against the decoded length
/// of its frame (P12-4).
///
/// # Errors
/// Returns the first violation in field order.
pub(super) fn check_page(
    mut content: Fields<'_>,
    decoded_length: u64,
    registry: NonZeroU64,
) -> Result<(), Working> {
    content.record(6)?;
    let at = content.offset();
    let revision = content.uint()?;
    if later_revision(revision, PAGE_REVISIONS, registry) {
        return Err(Working::Later(at));
    }
    if !(1..=PAGE_REVISIONS).contains(&revision) {
        return Err(error(MalformedReason::OutOfRange, at).into());
    }
    content.fixed_bytes::<DIGEST_LENGTH>()?;
    pin(&mut content, registry)?;
    let at = content.offset();
    if content.uint()? > 1 {
        return Err(error(MalformedReason::OutOfRange, at).into());
    }
    let at = content.offset();
    if content.uint()? > LAST_COORDINATE {
        return Err(error(MalformedReason::OutOfRange, at).into());
    }
    let at = content.offset();
    let slot = content.uint()?;
    if !(SLOT_LENGTHS.0..=SLOT_LENGTHS.1).contains(&slot) {
        return Err(error(MalformedReason::OutOfRange, at).into());
    }
    if slot != decoded_length {
        return Err(error(MalformedReason::InconsistentCounts, at).into());
    }
    Ok(content.finish()?)
}

/// Judge the content record and the descriptor record of an `executable`
/// (P12-4, P12-9).
///
/// # Errors
/// Returns the first violation in field order.
pub(super) fn check_descriptor(
    mut content: Fields<'_>,
    descriptor: Fields<'_>,
    registry: NonZeroU64,
) -> Result<(), Working> {
    content.record(1)?;
    let at = content.offset();
    let revision = content.uint()?;
    if later_revision(revision, DESCRIPTOR_REVISION, registry) {
        return Err(Working::Later(at));
    }
    if revision != DESCRIPTOR_REVISION {
        return Err(error(MalformedReason::OutOfRange, at).into());
    }
    content.finish()?;
    read_descriptor(descriptor, registry)
}

fn read_descriptor(mut fields: Fields<'_>, registry: NonZeroU64) -> Result<(), Working> {
    fields.record(DESCRIPTOR_FIELDS)?;
    iri(&mut fields)?;
    asset_pin(&mut fields, registry)?;
    label(&mut fields)?;
    label(&mut fields)?;
    let at = fields.offset();
    if fields.uint()? == 0 {
        return Err(error(MalformedReason::OutOfRange, at).into());
    }
    asset_pin(&mut fields, registry)?;
    pin(&mut fields, registry)?;
    pin(&mut fields, registry)?;
    parameters(&mut fields)?;
    parameters(&mut fields)?;
    label_set(&mut fields)?;
    grants(&mut fields)?;
    grants(&mut fields)?;
    label_set(&mut fields)?;
    limits(&mut fields)?;
    Ok(fields.finish()?)
}

/// A pin: the P4 qualified name of the exact object bytes with their length.
///
/// The algorithm is an enumeration of P4: the value 0 and a value no version
/// assigns are `unregistered_value`, and a value only a later registry could
/// assign makes the frame of a later segment a frame of unknown type.
fn pin(fields: &mut Fields<'_>, registry: NonZeroU64) -> Result<(), Working> {
    fields.record(2)?;
    fields.record(2)?;
    let at = fields.offset();
    let algorithm = fields.uint()?;
    if algorithm != PIN_ALGORITHM {
        return Err(if algorithm != 0 && registry.get() > REGISTRY_VERSION {
            Working::Later(at)
        } else {
            error(MalformedReason::UnregisteredValue, at).into()
        });
    }
    fields.fixed_bytes::<DIGEST_LENGTH>()?;
    fields.uint()?;
    Ok(())
}

/// An asset IRI paired with a pin.
fn asset_pin(fields: &mut Fields<'_>, registry: NonZeroU64) -> Result<(), Working> {
    fields.record(2)?;
    iri(fields)?;
    pin(fields, registry)
}

fn iri(fields: &mut Fields<'_>) -> Result<(), WireError> {
    bounded_text(fields, IRI_LIMIT).map(|_| ())
}

pub(super) fn label<'a>(fields: &mut Fields<'a>) -> Result<&'a str, WireError> {
    bounded_text(fields, LABEL_LIMIT)
}

/// Nonempty UTF-8 text of at most `limit` bytes.
pub(super) fn bounded_text<'a>(
    fields: &mut Fields<'a>,
    limit: usize,
) -> Result<&'a str, WireError> {
    let at = fields.offset();
    let text = fields.text()?;
    if text.is_empty() || text.len() > limit {
        return Err(error(MalformedReason::OutOfRange, at));
    }
    Ok(text)
}

/// The count of a list or set, at most [`MEMBER_LIMIT`].
fn members(fields: &mut Fields<'_>) -> Result<u64, WireError> {
    let at = fields.offset();
    let count = fields.array()?;
    if count > MEMBER_LIMIT {
        return Err(error(MalformedReason::OutOfRange, at));
    }
    Ok(count)
}

/// A list of ordered parameter records with distinct labels. The types are
/// those of the state schema except `enum`.
fn parameters(fields: &mut Fields<'_>) -> Result<(), WireError> {
    let count = members(fields)?;
    // `members` bounds the count, so the labels seen fit one fixed array.
    let mut seen = [""; MEMBER_LIMIT as usize];
    for index in 0..count as usize {
        fields.record(4)?;
        let at = fields.offset();
        let name = label(fields)?;
        if seen[..index].contains(&name) {
            return Err(error(MalformedReason::UnorderedOrRepeated, at));
        }
        seen[index] = name;
        let at = fields.offset();
        let kind = label(fields)?;
        label(fields)?;
        let at_width = fields.offset();
        let width = fields.uint()?;
        let admitted = match kind {
            "uint" | "int" => matches!(width, 1 | 2 | 4 | 8),
            "object" => width == 32,
            "bytes" => (1..=BYTE_STRING_LIMIT).contains(&width),
            _ => return Err(error(MalformedReason::ForbiddenCombination, at)),
        };
        if !admitted {
            return Err(error(MalformedReason::OutOfRange, at_width));
        }
    }
    Ok(())
}

/// A set of labels in ascending order of their encodings, without repeats.
fn label_set(fields: &mut Fields<'_>) -> Result<(), WireError> {
    let count = members(fields)?;
    let mut previous: Option<&[u8]> = None;
    for _ in 0..count {
        let at = fields.offset();
        let start = fields.remaining();
        label(fields)?;
        let encoded = &start[..start.len() - fields.remaining().len()];
        if previous.is_some_and(|before| before >= encoded) {
            return Err(error(MalformedReason::UnorderedOrRepeated, at));
        }
        previous = Some(encoded);
    }
    Ok(())
}

/// A list of field grants in increasing identifier then index order with
/// disjoint ranges.
fn grants(fields: &mut Fields<'_>) -> Result<(), WireError> {
    let count = members(fields)?;
    // The first index that the next grant of the same field can use.
    let mut next: Option<(u64, u128)> = None;
    for _ in 0..count {
        fields.record(3)?;
        let at = fields.offset();
        let id = fields.uint()?;
        let first = fields.uint()?;
        let at_count = fields.offset();
        let length = fields.uint()?;
        if length == 0 {
            return Err(error(MalformedReason::OutOfRange, at_count));
        }
        let ordered = match next {
            Some((before, _)) if id < before => false,
            Some((before, end)) if id == before => u128::from(first) >= end,
            _ => true,
        };
        if !ordered {
            return Err(error(MalformedReason::UnorderedOrRepeated, at));
        }
        next = Some((id, u128::from(first) + u128::from(length)));
    }
    Ok(())
}

/// The record of instruction, memory byte, host call, output byte and dirty
/// byte ceilings.
fn limits(fields: &mut Fields<'_>) -> Result<(), WireError> {
    fields.record(LIMIT_CEILINGS)?;
    for _ in 0..LIMIT_CEILINGS {
        fields.uint()?;
    }
    Ok(())
}
