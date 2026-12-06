// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Native factory retirement bookkeeping under the original supplemental grant.

use crate::store::ObjectGrant;
use purrdf_core::FastMap;
use purrdf_lex::allocation::{Admission, Memory, OrderedTable, StorageError};

/// A scratch operation either borrows the original account or retains the
/// existing resident allocation policy. The policy never owns a cursor.
pub(crate) enum JoinMemory<'a, 's> {
    Resident,
    Original(JoinAccount<'a, 's>),
}

pub(crate) struct JoinAccount<'a, 's> {
    memory: &'a mut Memory<'s, dyn Admission + 's>,
    pub(crate) index_grant: ObjectGrant,
}

impl<'s> core::ops::Deref for JoinAccount<'_, 's> {
    type Target = Memory<'s, dyn Admission + 's>;

    fn deref(&self) -> &Self::Target {
        self.memory
    }
}

impl core::ops::DerefMut for JoinAccount<'_, '_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.memory
    }
}

impl JoinMemory<'_, '_> {
    pub(crate) fn with_original<T, A: Admission + ?Sized>(
        memory: &mut Memory<'_, A>,
        operation: impl FnOnce(&mut JoinMemory<'_, '_>) -> T,
    ) -> T {
        Self::with_original_source(memory, ObjectGrant::Resident, operation)
    }

    /// Authorize caches retained by an input that moves with this account.
    pub(crate) fn with_original_source<T, A: Admission + ?Sized>(
        memory: &mut Memory<'_, A>,
        index_grant: ObjectGrant,
        operation: impl FnOnce(&mut JoinMemory<'_, '_>) -> T,
    ) -> T {
        memory.with_account(|mut original, live| {
            let mut memory = Memory::resume(&mut original as &mut dyn Admission, live);
            let result = operation(&mut JoinMemory::Original(JoinAccount {
                memory: &mut memory,
                index_grant,
            }));
            (result, memory.admitted_bytes())
        })
    }

    pub(crate) fn push<T>(&mut self, values: &mut Vec<T>, value: T) -> Result<(), StorageError> {
        if values.len() == values.capacity()
            && let Self::Original(memory) = self
        {
            memory.reserve_for_push(values)?;
        }
        values.push(value);
        Ok(())
    }

    pub(crate) fn reserve<T>(
        &mut self,
        values: &mut Vec<T>,
        required: usize,
    ) -> Result<(), StorageError> {
        match self {
            Self::Resident => values.reserve_exact(required.saturating_sub(values.len())),
            Self::Original(memory) => memory.reserve(values, required)?,
        }
        Ok(())
    }

    pub(crate) fn boxed<T>(&mut self, value: T) -> Result<Box<T>, StorageError> {
        match self {
            Self::Resident => Ok(Box::new(value)),
            Self::Original(memory) => memory.boxed(value),
        }
    }

    pub(crate) fn release_box<T>(&mut self, value: Box<T>) -> Result<(), StorageError> {
        drop(value);
        self.release_bytes(size_of::<T>())
    }

    pub(crate) fn release<T>(&mut self, values: Vec<T>) -> Result<(), StorageError> {
        match self {
            Self::Resident => drop(values),
            Self::Original(memory) => memory.release_vec(values)?,
        }
        Ok(())
    }

    pub(crate) fn release_bytes(&mut self, bytes: usize) -> Result<(), StorageError> {
        if let Self::Original(memory) = self {
            memory.release_bytes(bytes)?;
        }
        Ok(())
    }
}

/// Retain one operation's work credit across factories that can pause.
/// A retry still polls the original stop authority without charging twice.
pub(crate) fn allow_unit(
    admitted: &mut bool,
    cost: usize,
    allow: &mut impl FnMut(usize) -> bool,
) -> bool {
    if *admitted {
        return allow(0);
    }
    if !allow(cost) {
        return false;
    }
    *admitted = true;
    true
}

/// The body owns only newly constructed local payloads; failed locals die
/// before their original refund. Preserve a refused refund as exact debt.
pub(crate) fn construct_in<T, A: Admission + ?Sized>(
    memory: &mut Memory<'_, A>,
    retired: &mut usize,
    body: impl FnOnce(&mut Memory<'_, A>) -> Result<T, StorageError>,
) -> Result<T, StorageError> {
    let before = memory.admitted_bytes();
    let result = memory.scope(body);
    if result.is_err() {
        record_factory_retirement(retired, before, 0, 0, memory.admitted_bytes());
    }
    result
}

pub(crate) fn reserve_ordered_in<K, V, A: Admission + ?Sized>(
    table: &mut OrderedTable<K, V>,
    memory: &mut Memory<'_, A>,
    retired: &mut usize,
) -> Result<(), StorageError> {
    let before = memory.admitted_bytes();
    let old = table.storage_bytes()?;
    let result = table.reserve_insert(memory);
    if result.is_err() {
        record_factory_retirement(
            retired,
            before,
            old,
            table.storage_bytes()?,
            memory.admitted_bytes(),
        );
    }
    result
}

pub(crate) fn reserve_index_in<K: Eq + std::hash::Hash, V, A: Admission + ?Sized>(
    map: &mut FastMap<K, V>,
    retained: &mut usize,
    additional: usize,
    memory: &mut Memory<'_, A>,
    retired: &mut usize,
) -> Result<(), StorageError> {
    let required = map
        .len()
        .checked_add(additional)
        .ok_or(StorageError::SizeOverflow)?;
    if required <= map.capacity() {
        return Ok(());
    }
    let before = memory.admitted_bytes();
    let old = *retained;
    let result =
        purrdf_core::hash::reserve_map_with_retained_memory(map, retained, required, memory);
    if result.is_err() {
        record_factory_retirement(retired, before, old, *retained, memory.admitted_bytes());
    }
    result
}

/// Native factories already admit their replacement before allocation. If the
/// old allocation dies but its shrink refuses, retain that still-held charge;
/// this bookkeeping admits no payload after construction and clones no grant.
pub(crate) fn record_factory_retirement(
    retired: &mut usize,
    before: usize,
    old: usize,
    new: usize,
    after: usize,
) {
    let retained = before
        .checked_sub(old)
        .and_then(|bytes| bytes.checked_add(new))
        .expect("a native factory retains its original protected layout");
    let released = after
        .checked_sub(retained)
        .expect("a native factory never releases a surviving layout");
    *retired = retired
        .checked_add(released)
        .expect("outstanding released layouts fit their original grant");
}

pub(crate) fn reserve_array_in<T, A: Admission + ?Sized>(
    values: &mut Vec<T>,
    memory: &mut Memory<'_, A>,
    retired: &mut usize,
    reserve: impl FnOnce(&mut Vec<T>, &mut Memory<'_, A>) -> Result<(), StorageError>,
) -> Result<(), StorageError> {
    let before = memory.admitted_bytes();
    let old = values
        .capacity()
        .checked_mul(size_of::<T>())
        .expect("an original valid array layout");
    let result = reserve(values, memory);
    if result.is_err() {
        let new = values
            .capacity()
            .checked_mul(size_of::<T>())
            .expect("a native valid array layout");
        record_factory_retirement(retired, before, old, new, memory.admitted_bytes());
    }
    result
}

pub(crate) fn reserve_array_growth<T, A: Admission + ?Sized>(
    values: &mut Vec<T>,
    required: usize,
    memory: &mut Memory<'_, A>,
    retired: &mut usize,
) -> Result<(), StorageError> {
    reserve_array_in(values, memory, retired, |values, memory| {
        let capacity = purrdf_lex::allocation::growth_capacity::<T>(values.capacity(), required)?;
        memory.reserve(values, capacity)
    })
}

/// First growth of a caller-resident array. Admit its replacement without
/// releasing any of the displaced backing from the new account.
pub(crate) fn grow_resident_array<T, A: Admission + ?Sized>(
    values: &mut Vec<T>,
    required: usize,
    memory: &mut Memory<'_, A>,
    retired: &mut usize,
) -> Result<(), StorageError> {
    debug_assert!(required > values.capacity());
    let capacity = purrdf_lex::allocation::growth_capacity::<T>(values.capacity(), required)?;
    let replacement = construct_in(memory, retired, |memory| {
        let mut replacement = Vec::new();
        memory.reserve(&mut replacement, capacity)?;
        if memory.admission().progress_enabled() {
            memory.admission_mut().checkpoint(values.len() as u64)?;
        }
        replacement.append(values);
        Ok(replacement)
    })?;
    *values = replacement;
    Ok(())
}

pub(crate) fn flush_retired_bytes<A: Admission + ?Sized>(
    bytes: &mut usize,
    memory: &mut Memory<'_, A>,
) -> Result<(), StorageError> {
    memory.release_bytes(*bytes)?;
    *bytes = 0;
    Ok(())
}
