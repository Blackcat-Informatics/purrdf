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
