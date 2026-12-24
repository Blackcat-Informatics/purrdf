// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::sync::Mutex;

use super::account::{Account, Grant};
use purrdf_core::dataset_view::lock_read_state;
use purrdf_core::{FastMap, hash::reserve_map_with_memory};
use purrdf_gts::v2::snapshot::native::ShardMember;
use purrdf_gts::v2::snapshot::{
    ObjectRead, SnapshotBounds, SnapshotError, SnapshotLocation, SnapshotRangeInput,
    SnapshotTraffic, VerifiedBlockLocation,
};
use purrdf_lex::allocation::Shared;

/// Exact physical responses from one immutable transport handle. The native
/// reader rechecks frame identity, role and both lengths whenever it decodes one.
struct Response {
    bytes: Vec<u8>,
    verified: Option<VerifiedBlockLocation>,
}
pub(super) struct Cached<R> {
    ranges: FastMap<(u64, u64), Response>,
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
    fn verified_block(&self, location: SnapshotLocation) -> Option<VerifiedBlockLocation> {
        self.ranges
            .get(&(location.start, location.encoded))?
            .verified
    }
    fn retain_verified_block(&mut self, pin: VerifiedBlockLocation) {
        let location = pin.location();
        if let Some(response) = self.ranges.get_mut(&(location.start, location.encoded)) {
            response.verified = Some(pin);
        }
    }

    fn range(
        &mut self,
        start: u64,
        length: u64,
        limits: SnapshotBounds,
        usage: &mut SnapshotTraffic,
    ) -> Result<Vec<u8>, SnapshotError> {
        self.range_recorded(start, length, limits, usage, None)
    }

    fn range_recorded(
        &mut self,
        start: u64,
        length: u64,
        limits: SnapshotBounds,
        usage: &mut SnapshotTraffic,
        trace: Option<&mut Vec<ObjectRead>>,
    ) -> Result<Vec<u8>, SnapshotError> {
        if length > limits.range_output {
            return Err(SnapshotError::Capacity);
        }
        let key = (start, length);
        if let Some(response) = self.ranges.get(&key) {
            let bytes = &response.bytes;
            let mut output = Vec::new();
            output.try_reserve_exact(bytes.len())?;
            output.extend_from_slice(bytes);
            return Ok(output);
        }
        let bytes = self
            .input
            .range_recorded(start, length, limits, usage, trace)?;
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
        self.ranges.insert(
            key,
            Response {
                bytes: saved,
                verified: None,
            },
        );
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
        let cache = memory
            .scope(|memory| {
                memory.add_bytes(Shared::<Mutex<Cached<T>>>::allocation_layout().size())?;
                Shared::try_new_with(|| Mutex::new(Cached::new(input, &self.account)))
                    .map_err(|_| purrdf_lex::allocation::StorageError::AllocationFailed)
            })
            .map_err(SnapshotError::Storage)?;
        self.members
            .insert(member.publication, (size, cache.clone()));
        Ok(Some((size, MemberInput(cache))))
    }
}

pub(super) struct MemberInput<T>(Transport<T>);
impl<T: SnapshotRangeInput> SnapshotRangeInput for MemberInput<T> {
    fn verified_block(&self, location: SnapshotLocation) -> Option<VerifiedBlockLocation> {
        lock_read_state(&self.0).verified_block(location)
    }
    fn retain_verified_block(&mut self, pin: VerifiedBlockLocation) {
        lock_read_state(&self.0).retain_verified_block(pin);
    }
    fn range(
        &mut self,
        start: u64,
        length: u64,
        limits: SnapshotBounds,
        usage: &mut SnapshotTraffic,
    ) -> Result<Vec<u8>, SnapshotError> {
        self.range_recorded(start, length, limits, usage, None)
    }

    fn range_recorded(
        &mut self,
        start: u64,
        length: u64,
        limits: SnapshotBounds,
        usage: &mut SnapshotTraffic,
        trace: Option<&mut Vec<ObjectRead>>,
    ) -> Result<Vec<u8>, SnapshotError> {
        lock_read_state(&self.0).range_recorded(start, length, limits, usage, trace)
    }
}
