// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Storage of the RDFC n-degree search that a run charges on its search account
//! when it selects search-state admission, and grows fallibly otherwise.

use purrdf_lex::allocation::{Admission, Memory, StorageError};

use super::{CanonHash, HashHex, hex_of};
use purrdf_hash::sha2::{Sha256, Sha384};

/// Whether this run charges its search state on the search account.
///
/// Either way growth is fallible and typed: an unadmitted buffer reports
/// [`StorageError::AllocationFailed`] and an admitted one the account's own
/// refusal. Release is a no-op when nothing was charged, so the charge and
/// release of one buffer always balance.
#[derive(Clone, Copy)]
pub(super) struct Charge {
    admit: bool,
}

impl Charge {
    pub(super) const fn new(admit: bool) -> Self {
        Self { admit }
    }

    pub(super) const fn admit(self) -> bool {
        self.admit
    }

    pub(super) fn push_str<S: Admission + ?Sized>(
        self,
        memory: &mut Memory<'_, S>,
        text: &mut String,
        suffix: &str,
    ) -> Result<(), StorageError> {
        if self.admit {
            memory.push_str(text, suffix)
        } else {
            text.try_reserve(suffix.len())
                .map_err(|_| StorageError::AllocationFailed)?;
            text.push_str(suffix);
            Ok(())
        }
    }

    pub(super) fn push<T, S: Admission + ?Sized>(
        self,
        memory: &mut Memory<'_, S>,
        values: &mut Vec<T>,
        value: T,
    ) -> Result<(), StorageError> {
        if self.admit {
            memory.push(values, value)
        } else {
            purrdf_lex::walk::try_push(values, value).map_err(|_| StorageError::AllocationFailed)
        }
    }

    /// Reserve room for exactly `required` entries, which the caller then fills.
    pub(super) fn reserve<T, S: Admission + ?Sized>(
        self,
        memory: &mut Memory<'_, S>,
        values: &mut Vec<T>,
        required: usize,
    ) -> Result<(), StorageError> {
        if self.admit {
            memory.reserve(values, required)
        } else {
            let additional = required.saturating_sub(values.len());
            values
                .try_reserve_exact(additional)
                .map_err(|_| StorageError::AllocationFailed)
        }
    }

    pub(super) fn release_vec<T, S: Admission + ?Sized>(
        self,
        memory: &mut Memory<'_, S>,
        values: Vec<T>,
    ) -> Result<(), StorageError> {
        if self.admit {
            memory.release_vec(values)
        } else {
            drop(values);
            Ok(())
        }
    }

    pub(super) fn release_string<S: Admission + ?Sized>(
        self,
        memory: &mut Memory<'_, S>,
        text: String,
    ) -> Result<(), StorageError> {
        if self.admit {
            memory.release_string(text)
        } else {
            drop(text);
            Ok(())
        }
    }
}

/// A digest in progress under the run's hash algorithm. Hashing a sequence of
/// pieces is the digest of their concatenation, so no joined text is built.
pub(super) enum RunningHash {
    Sha256(Sha256),
    Sha384(Sha384),
}

impl RunningHash {
    pub(super) fn new(hash: CanonHash) -> Self {
        match hash {
            CanonHash::Sha256 => Self::Sha256(Sha256::new()),
            CanonHash::Sha384 => Self::Sha384(Sha384::new()),
        }
    }

    pub(super) fn update(&mut self, bytes: &[u8]) {
        match self {
            Self::Sha256(hasher) => hasher.update(bytes),
            Self::Sha384(hasher) => hasher.update(bytes),
        }
    }

    pub(super) fn finish(self) -> HashHex {
        match self {
            Self::Sha256(hasher) => hex_of(&hasher.finalize()),
            Self::Sha384(hasher) => hex_of(&hasher.finalize()),
        }
    }
}

pub(super) struct NDegreeCandidate<Id> {
    pub(super) path: String,
    /// The related blanks this permutation issues first, searched in order.
    pub(super) recursion: Vec<Id>,
    /// How many of `recursion` have been started.
    pub(super) started: usize,
    pub(super) pending: Option<Id>,
    /// All completed children depend only on this prefix of the current permutation.
    pub(super) dependency_prefix: usize,
}

impl<Id: Copy> NDegreeCandidate<Id> {
    /// Children not yet started.
    pub(super) fn remaining(&self) -> usize {
        self.recursion.len() - self.started
    }

    pub(super) fn start_next(&mut self) -> Option<Id> {
        let next = self.recursion.get(self.started).copied()?;
        self.started += 1;
        Some(next)
    }
}

/// Reusable permutation buffers, empty while a candidate holds them.
pub(super) struct Spare<Id> {
    pub(super) path: String,
    pub(super) recursion: Vec<Id>,
}

impl<Id> Spare<Id> {
    pub(super) const fn new() -> Self {
        Self {
            path: String::new(),
            recursion: Vec::new(),
        }
    }

    /// Take the buffers for the next permutation.
    pub(super) fn take(&mut self) -> (String, Vec<Id>) {
        (
            std::mem::take(&mut self.path),
            std::mem::take(&mut self.recursion),
        )
    }

    /// Return a finished permutation's buffers, emptied, for the next one.
    pub(super) fn recycle(&mut self, mut path: String, mut recursion: Vec<Id>) {
        path.clear();
        recursion.clear();
        self.path = path;
        self.recursion = recursion;
    }
}

/// A **lazy** permutation generator, exhaustive by default (identity first, then
/// lexicographic position order). The solver can seed the minimum fixed-label
/// ordering and select that single candidate after proving it sufficient.
/// Retain the group and one position vector, borrowing the current order
/// without copying the items on each attempt.
pub(super) struct Permutations<T> {
    pub(super) items: Vec<T>,
    pub(super) idx: Vec<usize>,
    pub(super) first: bool,
    pub(super) done: bool,
    /// The solver proved the first ordering sufficient for a fixed-label group.
    pub(super) single: bool,
}

impl<T: Copy + PartialEq> Permutations<T> {
    /// Build the generator, reserving its position vector through `charge`.
    ///
    /// # Errors
    /// Returns the storage refusal for the position vector; `items` is dropped
    /// with the generator it would have joined.
    pub(super) fn new<S: Admission + ?Sized>(
        items: Vec<T>,
        single: bool,
        charge: Charge,
        memory: &mut Memory<'_, S>,
    ) -> Result<Self, StorageError> {
        let mut idx = Vec::new();
        charge.reserve(memory, &mut idx, items.len())?;
        idx.extend(0..items.len());
        Ok(Self {
            idx,
            items,
            first: true,
            // An empty group still has exactly one (empty) permutation.
            done: false,
            single,
        })
    }

    /// Advance to the next candidate without borrowing its items.
    pub(super) fn advance(&mut self) -> bool {
        if self.done {
            return false;
        }
        if self.first {
            self.first = false;
            self.done = self.single || self.items.len() <= 1;
        } else if !next_permutation(&mut self.idx) {
            self.done = true;
            return false;
        }
        true
    }

    /// Read the order after a successful advance.
    pub(super) fn current(&self) -> impl Iterator<Item = T> + '_ {
        self.idx.iter().map(|&index| self.items[index])
    }

    /// The current occurrence prefix needed to preserve an issued dependency.
    pub(super) fn required_prefix(&self, id: T) -> usize {
        self.idx
            .iter()
            .position(|&index| self.items[index] == id)
            .map_or(0, |position| position + 1)
    }

    /// Leave the current prefix at its final suffix ordering. The next obtained
    /// candidate is then the first of the next prefix block, charged by the caller.
    pub(super) fn skip_remaining_prefix(&mut self, prefix: usize) {
        self.idx[prefix..].sort_unstable_by(|left, right| right.cmp(left));
    }
}

/// In-place next lexicographic permutation of `a`; `false` if `a` was the last.
pub(super) fn next_permutation(a: &mut [usize]) -> bool {
    let n = a.len();
    if n < 2 {
        return false;
    }
    let mut i = n - 1;
    while i > 0 && a[i - 1] >= a[i] {
        i -= 1;
    }
    if i == 0 {
        return false;
    }
    let mut j = n - 1;
    while a[j] <= a[i - 1] {
        j -= 1;
    }
    a.swap(i - 1, j);
    a[i..].reverse();
    true
}
