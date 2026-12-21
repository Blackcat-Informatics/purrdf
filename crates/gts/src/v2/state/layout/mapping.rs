// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Verify the authorized mapping over two independently validated images.
//! Exact coverage and zero padding make field equality byte exhaustive.

use super::super::{Error, Frozen, Meter, Release, Resource, ValueName};
use super::{Column, Domain, Table};
use purrdf_model::layout::Value;

/// A contiguous run of elements in one schema field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Elements {
    /// Field ID in the corresponding definition.
    pub field: u64,
    /// Zero-based first element.
    pub first: u64,
    /// Positive number of elements.
    pub count: u64,
}

/// One independently authorized part of a migration. Cover every old and
/// new element exactly once, in increasing index order within each field.
/// A missing value denotes absence, distinct from a present zero.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mapping<'a> {
    /// Preserve the value, type, unit, dictionary and presence of every
    /// element. A numeric field may change width if all values still fit.
    Copy {
        /// Old field range.
        from: Elements,
        /// New field range of equal length.
        to: Elements,
    },
    /// Retain the exact bytes as an immutable asset and store their P4
    /// digest in the corresponding object field. Preserve presence.
    StoreObject {
        /// Old byte strings.
        from: Elements,
        /// New object references of equal count.
        to: Elements,
    },
    /// An explicit conversion with independently authorized input and
    /// output values in their respective P12 transfer encodings. Use
    /// single elements. Bind both definitions in the mapping grant.
    Convert {
        /// Old element.
        from: Elements,
        /// Required old value without the presence byte.
        before: Option<&'a [u8]>,
        /// New element.
        to: Elements,
        /// Required new value without the presence byte.
        after: Option<&'a [u8]>,
    },
    /// Introduce a range with an explicit default for each element.
    Add {
        /// New elements.
        to: Elements,
        /// Default value without the presence byte.
        value: Option<&'a [u8]>,
    },
    /// Remove exactly the authorized old elements.
    Remove(Elements),
}

impl std::fmt::Debug for Mapping<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mapping").finish_non_exhaustive()
    }
}

struct Coverage<'a> {
    table: &'a Table,
    next: Vec<u64>,
}

impl<'a> Coverage<'a> {
    fn new(table: &'a Table, meter: &mut Meter) -> Result<Self, Error> {
        meter.debit(Resource::Work, table.columns.len() as u64 * 2)?;
        let mut next = Vec::new();
        next.try_reserve_exact(table.columns.len())?;
        next.resize(table.columns.len(), 0);
        Ok(Self { table, next })
    }

    fn take(&mut self, range: Elements, meter: &mut Meter) -> Result<&'a Column, Error> {
        meter.debit(Resource::Work, 13)?;
        let position = self.table.position(range.field)?;
        let column = &self.table.columns[position];
        let end = range
            .first
            .checked_add(range.count)
            .ok_or(Error::Overflow)?;
        if range.count == 0 || self.next[position] != range.first || end > column.count {
            return Err(Error::Invalid);
        }
        meter.debit(Resource::Fields, range.count)?;
        meter.debit(Resource::Work, range.count * (1 + column.size as u64))?;
        self.next[position] = end;
        Ok(column)
    }

    fn finish(self) -> Result<(), Error> {
        if self
            .next
            .iter()
            .zip(&self.table.columns)
            .any(|(&n, c)| n != c.count)
        {
            return Err(Error::Invalid);
        }
        Ok(())
    }
}

impl Column {
    fn same_type(&self, other: &Self) -> bool {
        self.unit == other.unit
            && self.dictionary == other.dictionary
            && matches!(
                (&self.domain, &other.domain),
                (Domain::Bytes, Domain::Bytes)
                    | (Domain::Object, Domain::Object)
                    | (Domain::Signed(..), Domain::Signed(..))
                    | (Domain::Unsigned(..), Domain::Unsigned(..))
                    | (Domain::Codes(_), Domain::Codes(_))
            )
    }

    fn require(&self, actual: Option<Value<'_>>, expected: Option<&[u8]>) -> Result<(), Error> {
        if actual != expected.map(|v| self.decode(v)).transpose()? {
            return Err(Error::Mismatch);
        }
        Ok(())
    }
}

impl Release<'_> {
    pub(in crate::v2::state) fn check_mapping(
        &self,
        source: &Release<'_>,
        frozen: &Frozen,
        mapping: &[Mapping<'_>],
        meter: &mut Meter,
    ) -> Result<(), Error> {
        let [(_, bytes), (manifest, record)] = frozen.objects();
        let prior = self.admission.previous.ok_or(Error::Mismatch)?;
        if prior.definition != source.admission.definition
            || prior.manifest != manifest
            || self.definition.instance != source.definition.instance
            || self.definition.epoch
                != source
                    .definition
                    .epoch
                    .checked_add(1)
                    .ok_or(Error::Overflow)?
            || self.assets.record(manifest, meter)? != record
            || self.assets.record(prior.definition, meter)?
                != source.assets.record(prior.definition, meter)?
        {
            return Err(Error::Mismatch);
        }
        let old = source.fields.open(bytes, &source.assets, meter)?;
        let new = self.fields.open(
            self.assets.bytes(self.definition.initial, meter)?,
            &self.assets,
            meter,
        )?;
        let mut input = Coverage::new(&source.fields, meter)?;
        let mut output = Coverage::new(&self.fields, meter)?;
        for &rule in mapping {
            meter.debit(Resource::Work, 1)?;
            match rule {
                Mapping::Remove(from) => {
                    input.take(from, meter)?;
                }
                Mapping::Add { to, value } => {
                    let target = output.take(to, meter)?;
                    for offset in 0..to.count {
                        target.require(new.read(target.handle, to.first + offset)?, value)?;
                    }
                }
                Mapping::Convert {
                    from,
                    to,
                    before,
                    after,
                } => {
                    if from.count != 1 || to.count != 1 {
                        return Err(Error::Invalid);
                    }
                    let origin = input.take(from, meter)?;
                    let target = output.take(to, meter)?;
                    origin.require(old.read(origin.handle, from.first)?, before)?;
                    target.require(new.read(target.handle, to.first)?, after)?;
                }
                Mapping::Copy { from, to } | Mapping::StoreObject { from, to } => {
                    let origin = input.take(from, meter)?;
                    let target = output.take(to, meter)?;
                    meter.debit(Resource::Work, origin.unit.len() as u64)?;
                    let store = matches!(rule, Mapping::StoreObject { .. });
                    let compatible = if store {
                        matches!(origin.domain, Domain::Bytes)
                            && matches!(target.domain, Domain::Object)
                    } else {
                        origin.same_type(target)
                    };
                    if !compatible || from.count != to.count {
                        return Err(Error::Mismatch);
                    }
                    for offset in 0..from.count {
                        let a = old.read(origin.handle, from.first + offset)?;
                        let b = new.read(target.handle, to.first + offset)?;
                        if store && let Some(Value::Bytes(data)) = a {
                            let pin = ValueName {
                                digest: meter.unit(data)?,
                                length: data.len() as u64,
                            };
                            if b != Some(Value::Bytes(&pin.digest))
                                || self.assets.bytes(pin, meter)? != data
                            {
                                return Err(Error::Mismatch);
                            }
                        } else if a != b {
                            return Err(Error::Mismatch);
                        }
                    }
                }
            }
        }
        input.finish()?;
        output.finish()
    }
}
