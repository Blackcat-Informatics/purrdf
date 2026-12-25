// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Explicitly authorized P12 invocation. Reading a descriptor never enters
//! either adapter. Each dispatch owns its memory and tentative effects.

mod effects;
mod host;
mod lua;
mod meter;
mod wasm;

#[cfg(test)]
pub(super) use lua::calculate;
#[cfg(test)]
pub(super) use wasm::arithmetic;

#[cfg(test)]
std::thread_local! {
    pub(in crate::v2) static ENTRY_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static RELEASED_INTENTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static READ_BYTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

use super::{
    Access, Digest, Error, Head, Invocation, Meter, Operation, Release, Request, Resource, Storage,
    ValueName, observation::FieldRange, protection::Plain,
};
use crate::v2::working::BYTE_STRING_LIMIT;
pub use effects::{Delivery, Effect, EffectHost, EffectKey, Reservation, Resolution};
use host::Handle;
pub use lua::RUNTIME as LUA;
use meter::Fuel;
pub use meter::{Budget, Cost};
pub use wasm::RUNTIME as WASM;

// Vec::truncate leaves the former contents outside the slice visible
// to the final wipe. Clear each discarded slot while it is still live.
fn discard<T: Copy + Default>(items: &mut Vec<T>, keep: usize) -> Result<(), Error> {
    let removed = items.get_mut(keep..).ok_or(Error::Invalid)?;
    purrdf_hash::wipe_secret(removed);
    items.truncate(keep);
    Ok(())
}

fn take<T: Copy + Default>(items: &mut Vec<T>) -> Result<T, Error> {
    let value = *items.last().ok_or(Error::Invalid)?;
    discard(items, items.len() - 1)?;
    Ok(value)
}

/// One pinned implementation, admitted features and charge schedule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Runtime<'a> {
    /// Exact runtime build.
    pub build: &'a str,
    /// Enabled language features.
    pub features: &'a str,
    /// Guest charge schedule revision.
    pub meter: u64,
}

/// Independent authority for the original operation. The storage host
/// checks the actor, audience, release, epoch, operation and generation
/// on each grant and keeps that authorization valid under the same fence.
#[derive(Clone, Copy)]
pub struct Grant<'a> {
    /// Policy governing the invocation and its allowed disclosures.
    pub policy: ValueName,
    /// Expected content and length of the program.
    pub program: ValueName,
    /// Permitted runtime, features and cost model.
    pub runtime: Runtime<'a>,
    /// Ceilings supplied separately from the descriptor.
    pub budget: Budget,
    /// Host calls permitted for this operation.
    pub imports: &'a [&'a str],
    /// Ranges that may be disclosed to the guest.
    pub reads: &'a [FieldRange],
    /// Ranges that may be updated.
    pub writes: &'a [FieldRange],
    /// Authorized intent labels. No permission to deliver an effect is implied.
    pub effects: &'a [&'a str],
    /// Permission to return output to the request's audience.
    pub disclose: bool,
    /// Check the exact value and presence masks. The second argument
    /// is true on write and false on read.
    pub authorize_bits: &'a dyn Fn(Access, bool) -> Result<(), Error>,
    /// Stop before the next charge when true.
    pub cancelled: &'a dyn Fn() -> bool,
}
purrdf_hash::debug_non_exhaustive!(['a] Grant<'a> {});

/// Execution context of a new publication. The committed head names the
/// original request, including its inputs and host observations.
pub struct Record {
    /// Head before this invocation.
    pub previous: Head,
    /// Authenticated actor.
    pub actor: Digest,
    /// Recipient of these results.
    pub audience: Digest,
    /// Policy for this operation.
    pub policy: ValueName,
    /// Descriptor selected from the original release.
    pub descriptor: Digest,
    /// Actual program pin.
    pub program: ValueName,
    /// Runtime build, feature set and meter revision.
    pub runtime: Runtime<'static>,
    /// Applicable ceilings after intersecting both grants.
    pub limits: Budget,
    /// Actual guest charges.
    pub charges: Budget,
}
purrdf_hash::debug_non_exhaustive!(Record {});

pub(super) struct Staged {
    record: Record,
    outputs: Vec<Plain>,
    intents: Vec<(String, Plain)>,
}

impl Staged {
    pub(super) fn commit(self, head: &Head) -> Results {
        #[cfg(test)]
        RELEASED_INTENTS.set(RELEASED_INTENTS.get() + self.intents.len());
        Results {
            head: *head,
            staged: self,
        }
    }
}

/// Execution evidence and data released only after durable verification.
/// No intent establishes that an external effect occurred.
pub struct Results {
    head: Head,
    staged: Staged,
}
purrdf_hash::debug_non_exhaustive!(Results {});

impl Results {
    /// Locally verified publication including the exact request identity.
    #[must_use]
    pub const fn head(&self) -> &Head {
        &self.head
    }

    /// Policy, program, prior state and charges of this execution.
    #[must_use]
    pub const fn record(&self) -> &Record {
        &self.staged.record
    }

    /// Each complete output in parameter order.
    pub fn outputs(&self) -> impl ExactSizeIterator<Item = &[u8]> {
        self.staged.outputs.iter().map(AsRef::as_ref)
    }

    /// Authorized effect labels and data in zero-based delivery order.
    pub fn intents(&self) -> impl ExactSizeIterator<Item = (&str, &[u8])> {
        self.staged
            .intents
            .iter()
            .map(|(name, bytes)| (name.as_str(), bytes.as_ref()))
    }
}

pub(super) fn contract(
    release: &Release<'_>,
    grant: &Grant<'_>,
    operation: &Operation<'_>,
    call: Invocation<'_>,
    meter: &mut Meter,
) -> Result<(), Error> {
    if grant.program != operation.code {
        return Err(Error::Mismatch);
    }
    if operation.descriptor != call.descriptor || operation.inputs.len() != call.inputs.len() {
        return Err(Error::Mismatch);
    }
    for (&input, parameter) in call.inputs.iter().zip(&operation.inputs) {
        if input.len() as u64 != parameter.width {
            return Err(Error::Mismatch);
        }
        if parameter.kind == "object" {
            release
                .assets
                .object(input.try_into().map_err(|_| Error::Invalid)?, meter)?;
        }
    }
    Ok(())
}

fn preflight(
    release: &Release<'_>,
    grant: &Grant<'_>,
    operation: &Operation<'_>,
    meter: &mut Meter,
) -> Result<Runtime<'static>, Error> {
    let runtime = match (operation.runtime, operation.abi) {
        ("wasm-core-1", 1) => wasm::RUNTIME,
        ("lua-5.4", 1) => lua::RUNTIME,
        _ => return Err(Error::Unsupported),
    };
    if grant.runtime != runtime {
        return Err(Error::Unsupported);
    }
    for length in [
        grant.imports.len(),
        grant.effects.len(),
        grant.reads.len(),
        grant.writes.len(),
    ] {
        super::request::list_size(length as u64)?;
        meter.debit(Resource::Fields, length as u64)?;
    }
    for &name in &operation.imports {
        if !matches!(
            name,
            "input" | "observe" | "read" | "write" | "output" | "effect"
        ) {
            return Err(Error::Unsupported);
        }
    }
    for range in grant.reads.iter().chain(grant.writes) {
        let last = range.last()?;
        if range.field > u64::from(u32::MAX) || last > u64::from(u32::MAX) {
            return Err(Error::Unsupported);
        }
        let access = release.fields.access(range.field, last)?;
        if access.value.bits.div_ceil(8) + 1 > BYTE_STRING_LIMIT {
            return Err(Error::Unsupported);
        }
    }
    Ok(runtime)
}

pub(super) struct Dispatch<'a> {
    pub(super) storage: &'a dyn Storage,
    pub(super) request: &'a Request<'a>,
    pub(super) previous: Head,
    pub(super) operation: Operation<'a>,
    pub(super) call: Invocation<'a>,
}

impl Dispatch<'_> {
    pub(super) fn run(
        self,
        release: &Release<'_>,
        image: &mut [u8],
        meter: &mut Meter,
    ) -> Result<Staged, Error> {
        let Self {
            storage,
            request,
            previous,
            operation,
            call,
        } = self;
        let grant = storage.guest(request)?;
        if grant.program != operation.code {
            return Err(Error::Mismatch);
        }
        let runtime = preflight(release, &grant, &operation, meter)?;
        let limits = grant.budget.intersect(operation.limits);
        let program = release.assets.bytes(operation.code, meter)?;
        meter.guest = Some(Budget::default());
        let mut fuel = Fuel {
            limits,
            used: Budget::default(),
            meter,
            cancelled: grant.cancelled,
        };
        for bytes in call.inputs.iter().chain(call.observations) {
            fuel.charge(Cost::Memory, bytes.len() as u64)?;
        }
        fuel.charge(Cost::Compilation, program.len() as u64)?;
        let length = image.len().div_ceil(8);
        let mut dirty = Vec::new();
        fuel.reserve(Cost::Memory, &mut dirty, length)?;
        dirty.resize(length, 0);
        let image = release.fields.open(image, &release.assets, fuel.meter)?;
        let record = Record {
            previous,
            actor: request.actor,
            audience: request.audience,
            descriptor: call.descriptor,
            program: operation.code,
            policy: grant.policy,
            runtime,
            limits,
            charges: Budget::default(),
        };
        let results = Staged {
            record,
            outputs: Vec::new(),
            intents: Vec::new(),
        };
        let mut handle = Handle {
            release,
            request,
            storage,
            grant,
            operation,
            call,
            image,
            fuel,
            dirty,
            results,
        };
        let status = if runtime == wasm::RUNTIME {
            wasm::run(program, &mut handle)?
        } else {
            lua::run(program, &mut handle)?
        };
        if status != 0 || handle.results.outputs.len() != handle.operation.outputs.len() {
            return Err(Error::GuestStatus {
                status,
                actual: handle.results.outputs.len(),
                expected: handle.operation.outputs.len(),
            });
        }
        handle.fuel.charge(Cost::Instructions, 0)?;
        handle.results.record.charges = handle.fuel.used;
        Ok(handle.results)
    }
}
