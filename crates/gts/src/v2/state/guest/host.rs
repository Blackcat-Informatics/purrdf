// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P12 §6 transaction-local transfers. Grant no raw image access to either VM.

use super::super::{
    Access, Error, Invocation, Operation, Release, Request, Resource, Storage,
    observation::FieldRange, protection::Plain,
};
use super::{Cost, Fuel, Grant, Staged};
use crate::v2::working::{BYTE_STRING_LIMIT, MEMBER_LIMIT};
use purrdf_model::layout::{StateImage, Value};

/// One instance borrows the tentative image and the admitted release. The
/// caller discards both the instance and its results on the first error.
pub(super) struct Handle<'a, 'file> {
    pub(super) release: &'a Release<'file>,
    pub(super) request: &'a Request<'a>,
    pub(super) storage: &'a dyn Storage,
    pub(super) grant: Grant<'a>,
    pub(super) operation: Operation<'a>,
    pub(super) call: Invocation<'a>,
    pub(super) image: StateImage<&'a mut [u8]>,
    pub(super) fuel: Fuel<'a>,
    pub(super) dirty: Vec<u8>,
    pub(super) results: Staged,
}

impl Handle<'_, '_> {
    pub(super) fn authorize_import(&mut self, name: &str) -> Result<(), Error> {
        let allowed = self.grant.imports;
        let declared = &self.operation.imports;
        self.fuel
            .meter
            .debit(Resource::Work, (allowed.len() + declared.len()) as u64)?;
        if !declared.contains(&name) || !allowed.contains(&name) {
            return Err(Error::Denied);
        }
        Ok(())
    }

    fn access(&mut self, field: u64, index: u64, write: bool) -> Result<Access, Error> {
        let (declared, granted) = if write {
            (&self.operation.writes, self.grant.writes)
        } else {
            (&self.operation.reads, self.grant.reads)
        };
        self.fuel.meter.debit(Resource::Fields, 1)?;
        self.fuel
            .meter
            .debit(Resource::Work, (declared.len() + granted.len()) as u64)?;
        let covers = |range: &FieldRange| {
            range.field == field
                && index
                    .checked_sub(range.first)
                    .is_some_and(|n| n < range.count)
        };
        if !declared.iter().any(covers) || !granted.iter().any(covers) {
            return Err(Error::Denied);
        }
        let access = self.release.fields.access(field, index)?;
        (self.grant.authorize_bits)(access, write)?;
        if write {
            self.storage.grant(self.request, access)?;
        }
        Ok(access)
    }

    fn touch(&mut self, access: Access) -> Result<(), Error> {
        for span in [Some(access.value), access.presence].into_iter().flatten() {
            for byte in span.byte_range() {
                let mask = 1 << (byte % 8);
                let index = usize::try_from(byte / 8).map_err(|_| Error::Overflow)?;
                let entry = self.dirty.get_mut(index).ok_or(Error::Invalid)?;
                if *entry & mask == 0 {
                    self.fuel.charge(Cost::Dirty, 1)?;
                    *entry |= mask;
                }
            }
        }
        Ok(())
    }

    fn transfer(
        &mut self,
        field: u32,
        first: u32,
        count: u32,
        write: bool,
    ) -> Result<(usize, usize), Error> {
        let count = u64::from(count);
        if !(1..=MEMBER_LIMIT).contains(&count) {
            return Err(Error::Trap);
        }
        let field = u64::from(field);
        let first = u64::from(first);
        let last = first + count - 1;
        if last > u64::from(u32::MAX) {
            return Err(Error::Trap);
        }
        let access = self.access(field, first, write)?;
        let size = access.value.bits.div_ceil(8) + 1;
        let length = size.checked_mul(count).ok_or(Error::Overflow)?;
        if length > BYTE_STRING_LIMIT {
            return Err(Error::Trap);
        }
        self.fuel.meter.debit(Resource::Work, length)?;
        for index in first + 1..=last {
            self.access(field, index, write)?;
        }
        Ok((size as usize, length as usize))
    }

    pub(super) fn read(
        &mut self,
        name: &str,
        args: &[u32],
        capacity: usize,
    ) -> Result<Plain, Error> {
        self.authorize_import(name)?;
        let mut result = Plain(Vec::new());
        match (name, args) {
            ("input" | "observe", &[index]) => {
                let list = if name == "input" {
                    self.call.inputs
                } else {
                    self.call.observations
                };
                let bytes = *list.get(index as usize).ok_or(Error::Trap)?;
                if bytes.len() > capacity {
                    return Err(Error::Trap);
                }
                self.fuel
                    .reserve(Cost::Memory, &mut result.0, bytes.len())?;
                result.0.extend_from_slice(bytes);
            }
            ("read", &[field, first, count]) => {
                let (width, length) = self.transfer(field, first, count, false)?;
                if capacity < length {
                    return Err(Error::Trap);
                }
                self.fuel.reserve(Cost::Memory, &mut result.0, length)?;
                result.0.resize(length, 0);
                for (i, row) in result.0.chunks_exact_mut(width).enumerate() {
                    let value = self.release.fields.read_checked(
                        &self.image,
                        u64::from(field),
                        u64::from(first) + i as u64,
                        |_| Ok(()),
                        self.fuel.meter,
                    )?;
                    let Some(value) = value else { continue };
                    row[0] = 1;
                    let data = &mut row[1..];
                    match value {
                        Value::Signed(n) => data.copy_from_slice(&n.to_le_bytes()[..width - 1]),
                        Value::Unsigned(n) => data.copy_from_slice(&n.to_le_bytes()[..width - 1]),
                        Value::Bytes(bytes) => data.copy_from_slice(bytes),
                        _ => return Err(Error::Invalid),
                    }
                }
            }
            _ => return Err(Error::Trap),
        }
        Ok(result)
    }

    pub(super) fn write(&mut self, name: &str, args: &[u32], bytes: &[u8]) -> Result<(), Error> {
        self.authorize_import(name)?;
        if bytes.len() as u64 > BYTE_STRING_LIMIT {
            return Err(Error::Trap);
        }
        match (name, args) {
            ("write", &[field, first, count]) => {
                let (width, length) = self.transfer(field, first, count, true)?;
                if bytes.len() != length {
                    return Err(Error::Trap);
                }
                let field = u64::from(field);
                let first = u64::from(first);
                let rows = bytes.chunks_exact(width);
                let fields = &self.release.fields;
                fields.check_transfer(
                    field,
                    rows.clone(),
                    &self.release.assets,
                    self.fuel.meter,
                )?;
                for index in first..first + u64::from(count) {
                    self.touch(fields.access(field, index)?)?;
                }
                fields.write_transfer(&mut self.image, field, first, rows)
            }
            ("output", &[index]) => {
                if !self.grant.disclose {
                    return Err(Error::Denied);
                }
                let index = index as usize;
                let param = self.operation.outputs.get(index).ok_or(Error::Trap)?;
                if index != self.results.outputs.len() || param.width != bytes.len() as u64 {
                    return Err(Error::Trap);
                }
                if param.kind == "object" {
                    self.release
                        .assets
                        .object(bytes.try_into().map_err(|_| Error::Trap)?, self.fuel.meter)?;
                }
                self.fuel.charge(Cost::Output, bytes.len() as u64)?;
                self.fuel
                    .reserve(Cost::Memory, &mut self.results.outputs, 1)?;
                self.fuel.charge(Cost::Memory, bytes.len() as u64)?;
                self.results.outputs.push(Plain(super::super::copy(bytes)?));
                Ok(())
            }
            ("effect", &[index]) => {
                let name = *self
                    .operation
                    .effects
                    .get(index as usize)
                    .ok_or(Error::Trap)?;
                self.fuel
                    .meter
                    .debit(Resource::Work, self.grant.effects.len() as u64)?;
                if !self.grant.effects.contains(&name) {
                    return Err(Error::Denied);
                }
                self.fuel.charge(Cost::Output, bytes.len() as u64)?;
                self.fuel
                    .reserve(Cost::Memory, &mut self.results.intents, 1)?;
                self.fuel
                    .charge(Cost::Memory, (name.len() + bytes.len()) as u64)?;
                let mut label = String::new();
                label.try_reserve_exact(name.len())?;
                label.push_str(name);
                self.results
                    .intents
                    .push((label, Plain(super::super::copy(bytes)?)));
                Ok(())
            }
            _ => Err(Error::Trap),
        }
    }
}
