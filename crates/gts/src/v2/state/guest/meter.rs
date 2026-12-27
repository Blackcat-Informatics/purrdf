// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P12 invocation charges. Compilation and execution use separate ledgers.

use super::super::{Error, Meter, Resource};

/// The resource whose next debit would exceed the admitted ceiling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cost {
    /// Dispatched instructions, including initialization.
    Instructions,
    /// Guest working storage and temporary buffers.
    Memory,
    /// Calls into the host, including byte and character functions.
    Calls,
    /// Bytes in output parameters and ordered effect requests.
    Output,
    /// Distinct bytes touched by a write, including presence.
    Dirty,
    /// Decoder, validator and compiler work before instantiation.
    Compilation,
    /// Bytes reserved during decoding, validation and compilation.
    CompilerMemory,
}

/// Explicit host limits or the total successful debits on an invocation.
/// Memory ceilings apply to cumulative reservations, including temporaries.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Budget {
    /// Instructions, bytes, calls, output bytes and dirty bytes in P12 order.
    pub execution: [u64; 5],
    /// Maximum compilation work.
    pub compilation: u64,
    /// Maximum compilation storage in bytes.
    pub compiler_memory: u64,
}

impl Budget {
    fn amount(&mut self, cost: Cost) -> &mut u64 {
        match cost {
            Cost::Instructions => &mut self.execution[0],
            Cost::Memory => &mut self.execution[1],
            Cost::Calls => &mut self.execution[2],
            Cost::Output => &mut self.execution[3],
            Cost::Dirty => &mut self.execution[4],
            Cost::Compilation => &mut self.compilation,
            Cost::CompilerMemory => &mut self.compiler_memory,
        }
    }

    pub(super) fn intersect(mut self, declared: [u64; 5]) -> Self {
        for (available, requested) in self.execution.iter_mut().zip(declared) {
            *available = (*available).min(requested);
        }
        self
    }
}

pub(super) struct Fuel<'a> {
    pub(super) meter: &'a mut Meter,
    pub(super) limits: Budget,
    pub(super) used: Budget,
    pub(super) cancelled: &'a dyn Fn() -> bool,
}

impl Fuel<'_> {
    pub(super) fn charge(&mut self, cost: Cost, units: u64) -> Result<(), Error> {
        if (self.cancelled)() {
            return Err(Error::Cancelled);
        }
        let used = self.used.amount(cost);
        let total = used.checked_add(units).ok_or(Error::Overflow)?;
        if total > *self.limits.amount(cost) {
            return Err(Error::GuestCapacity {
                cost,
                requested: total,
            });
        }
        self.meter.debit(Resource::Work, units)?;
        *used = total;
        self.meter.guest = Some(self.used);
        Ok(())
    }

    pub(super) fn reserve<T>(
        &mut self,
        cost: Cost,
        items: &mut Vec<T>,
        count: usize,
    ) -> Result<(), Error> {
        let required = (items.len() as u64)
            .checked_add(count as u64)
            .ok_or(Error::Overflow)?;
        let capacity = items.capacity() as u64;
        if required <= capacity {
            return Ok(());
        }
        // Grow incrementally declared locals and result lists geometrically.
        // Charge the capacity increase and the possible copy of the old prefix.
        let target = required.max(capacity.checked_mul(2).ok_or(Error::Overflow)?);
        let width = size_of::<T>() as u64;
        let bytes = (target - capacity)
            .checked_mul(width)
            .ok_or(Error::Overflow)?;
        self.charge(cost, bytes)?;
        self.meter
            .debit(Resource::Work, (items.len() as u64) * width)?;
        let new_capacity = usize::try_from(target).map_err(|_| Error::Unsupported)?;
        items.try_reserve_exact(new_capacity - items.len())?;
        Ok(())
    }
}

impl thin_rust_error::StructuredError for Cost {
    thin_rust_error::error_visit! {
        Instructions => "gts-guest-instructions" {},
        Memory => "gts-guest-memory" {},
        Calls => "gts-guest-calls" {},
        Output => "gts-guest-output" {},
        Dirty => "gts-guest-dirty" {},
        Compilation => "gts-guest-compilation" {},
        CompilerMemory => "gts-guest-compiler-memory" {},
    }
}
