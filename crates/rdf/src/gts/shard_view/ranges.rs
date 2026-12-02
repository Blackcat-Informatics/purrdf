// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::sync::Mutex;

use super::account::{Account, Grant, lock};
use purrdf_core::{FastMap, hash::reserve_map_with_memory};
use purrdf_gts::v2::snapshot::native::ShardMember;
use purrdf_gts::v2::snapshot::{
    SnapshotBounds, SnapshotError, SnapshotRangeInput, SnapshotTraffic,
};
use purrdf_lex::allocation::Shared;

/// Exact physical responses from one immutable transport handle. The native
/// reader rechecks frame identity, role and both lengths whenever it decodes one.
pub(super) struct Cached<R> {
    ranges: FastMap<(u64, u64), Vec<u8>>,
    grant: Grant,
    input: R,
}

impl<R> Cached<R> {
    pub(super) fn new(input: R, account: &Account) -> Self {
        Self {
            input,
            ranges: FastMap::default(),
            grant: account.grant(),
        }
    }
}

impl<R: SnapshotRangeInput> SnapshotRangeInput for Cached<R> {
    fn range(
        &mut self,
        start: u64,
        length: u64,
        limits: SnapshotBounds,
        usage: &mut SnapshotTraffic,
    ) -> Result<Vec<u8>, SnapshotError> {
        if length > limits.range_output {
            return Err(SnapshotError::Capacity);
        }
        let key = (start, length);
        if let Some(bytes) = self.ranges.get(&key) {
            let mut output = Vec::new();
            output.try_reserve_exact(bytes.len())?;
            output.extend_from_slice(bytes);
            return Ok(output);
        }
        let bytes = self.input.range(start, length, limits, usage)?;
        if bytes.len() as u64 != length {
            return Err(SnapshotError::ResponseLength {
                expected: usize::try_from(length).map_err(|_| SnapshotError::Capacity)?,
                received: bytes.len(),
            });
        }
        let mut memory = self.grant.memory();
        let required = self
            .ranges
            .len()
            .checked_add(1)
            .ok_or(SnapshotError::Capacity)?;
        reserve_map_with_memory(&mut self.ranges, required, &mut memory)
            .map_err(SnapshotError::Storage)?;
        let mut saved = Vec::new();
        memory
            .reserve(&mut saved, bytes.len())
            .map_err(SnapshotError::Storage)?;
        saved.extend_from_slice(&bytes);
        self.ranges.insert(key, saved);
        Ok(bytes)
    }
}

type Transport<T> = Shared<Mutex<Cached<T>>>;

pub(super) struct Sources<F, T> {
    open: F,
    members: FastMap<[u8; 32], (u64, Transport<T>)>,
    grant: Grant,
    account: Account,
}

impl<F, T> Sources<F, T>
where
    F: FnMut(&ShardMember) -> Result<Option<(u64, T)>, SnapshotError>,
    T: SnapshotRangeInput,
{
    pub(super) fn new(open: F, account: &Account) -> Self {
        Self {
            open,
            members: FastMap::default(),
            grant: account.grant(),
            account: account.clone(),
        }
    }
    pub(super) fn resolve(
        &mut self,
        member: &ShardMember,
    ) -> Result<Option<(u64, MemberInput<T>)>, SnapshotError> {
        if let Some((size, input)) = self.members.get(&member.publication) {
            if *size != member.extent {
                return Err(SnapshotError::Identity);
            }
            return Ok(Some((*size, MemberInput(input.clone()))));
        }
        let Some((size, input)) = (self.open)(member)? else {
            return Ok(None);
        };
        if size != member.extent {
            return Err(SnapshotError::Identity);
        }
        let required = self
            .members
            .len()
            .checked_add(1)
            .ok_or(SnapshotError::Capacity)?;
        let mut memory = self.grant.memory();
        reserve_map_with_memory(&mut self.members, required, &mut memory)
            .map_err(SnapshotError::Storage)?;
        memory
            .add_bytes(Shared::<Mutex<Cached<T>>>::allocation_layout().size())
            .map_err(SnapshotError::Storage)?;
        let cache =
            Shared::try_new(Mutex::new(Cached::new(input, &self.account))).map_err(|_| {
                SnapshotError::Storage(purrdf_lex::allocation::StorageError::AllocationFailed)
            })?;
        self.members
            .insert(member.publication, (size, cache.clone()));
        Ok(Some((size, MemberInput(cache))))
    }
}

pub(super) struct MemberInput<T>(Transport<T>);
impl<T: SnapshotRangeInput> SnapshotRangeInput for MemberInput<T> {
    fn range(
        &mut self,
        start: u64,
        length: u64,
        limits: SnapshotBounds,
        usage: &mut SnapshotTraffic,
    ) -> Result<Vec<u8>, SnapshotError> {
        lock(&self.0).range(start, length, limits, usage)
    }
}
