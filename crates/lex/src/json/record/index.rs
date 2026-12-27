// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Declared-order indexing of a record object and internally tagged records.

use super::{DecodeError, Member, Record};
use crate::json::Value;

/// Read an internal discriminant before selecting the payload fields.
/// The returned reader already accounts for the tag when checking for
/// undeclared members. Call [`Record::deny_unknown`] for closed variants.
///
/// # Errors
/// Returns the original object, missing field, duplicate or variant refusal.
pub fn tagged<'a>(
    value: &'a Value,
    label: &str,
    discriminator: &'static str,
    variants: &[&str],
) -> Result<(&'a str, Record<'a>), DecodeError> {
    let mut record = Record::new(value, label)?;
    let tag = record.tag(discriminator, variants)?;
    Ok((tag, record))
}

/// A borrowed JSON object indexed by the declared member names of a record.
#[derive(Debug)]
pub struct Index<'a, const N: usize> {
    value: &'a Value,
    label: &'static str,
    names: &'static [&'static str; N],
    slots: [Member<'a>; N],
    unknown: Option<(&'a str, &'a Value)>,
}

impl<const N: usize> Index<'_, N> {
    /// Start a strict record reader. Request each declared name once in order.
    /// Call [`Record::deny_unknown`] after the last field to close the record.
    ///
    /// # Errors
    /// Returns a lexical type refusal if the input is not an object.
    pub fn reader(&self) -> Result<Record<'_>, DecodeError> {
        Record::indexed(
            self.value,
            self.label,
            self.names,
            &self.slots,
            self.unknown,
        )
    }
}

/// Index one object by distinct static names in declaration order, in one
/// pass over its members. Repeated and undeclared names keep their place in
/// refusal order: a repeated name is refused when its field is read, and the
/// first undeclared member in document order after every field.
///
/// # Errors
/// Returns the strict record refusal if the input is not an object.
pub fn index<'a, const N: usize>(
    value: &'a Value,
    label: &'static str,
    names: &'static [&'static str; N],
) -> Result<Index<'a, N>, DecodeError> {
    let Value::Object(object) = value else {
        return Err(DecodeError::invalid_type(value, label));
    };
    let mut slots = [Member::Absent; N];
    let mut unknown = None;
    for (ordinal, (key, member)) in object.iter().enumerate() {
        // A document written from this declaration visits each name once, in order.
        let index = if names.get(ordinal).is_some_and(|name| *name == key) {
            ordinal
        } else if let Some(index) = names.iter().position(|name| *name == key) {
            index
        } else {
            unknown.get_or_insert((key.as_str(), member));
            continue;
        };
        slots[index] = match slots[index] {
            Member::Absent => Member::Present(member),
            Member::Present(_) | Member::Duplicate => Member::Duplicate,
        };
    }
    Ok(Index {
        value,
        label,
        names,
        slots,
        unknown,
    })
}
