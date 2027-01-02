// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The layout of the term index: one fixed-width slot for each term, placed in
//! an open-addressed table by a keyed digest of the term's complete key.
//!
//! Entries are taken in the order of digest, then identifier. Each goes to its
//! home slot, or to the first slot after its predecessor where that is later.
//! The table is thus sorted, holds no wrapped run and has one possible content
//! for a dictionary.

use std::sync::OnceLock;

use purrdf_hash::blake3;

use super::format::{self, Reader};
use super::{SEGMENTED_TERM_INDEX_DOMAIN, SegmentedError};
use crate::GlobalTermId;

/// A little-endian digest, then an identifier. An empty slot is all zero: the
/// stored form of an identifier is never zero.
pub(super) const SLOT_BYTES: usize = 16;

/// The keyed digest of an encoded term key, given in consecutive parts.
pub(super) struct KeyDigest(blake3::Hasher);

impl KeyDigest {
    pub(super) fn new() -> Self {
        static KEY: OnceLock<[u8; 32]> = OnceLock::new();
        let key = KEY.get_or_init(|| blake3::derive_key(SEGMENTED_TERM_INDEX_DOMAIN.as_str(), b""));
        Self(blake3::Hasher::new_keyed(key))
    }

    pub(super) fn update(&mut self, part: &[u8]) {
        self.0.update(part);
    }

    pub(super) fn finish(self) -> u64 {
        let [a, b, c, d, e, f, g, h, ..] = *self.0.finalize().as_bytes();
        u64::from_le_bytes([a, b, c, d, e, f, g, h])
    }

    pub(super) fn of<'a>(parts: impl IntoIterator<Item = &'a [u8]>) -> u64 {
        let mut digest = Self::new();
        for part in parts {
            digest.update(part);
        }
        digest.finish()
    }
}

pub(super) const fn slots_per_page(block_bytes: u32) -> u64 {
    (block_bytes as u64 - 9) / SLOT_BYTES as u64
}

/// Pages of the table for `terms` entries: at least one slot in nine is empty.
pub(super) fn pages(terms: u64, block_bytes: u32) -> Result<u64, SegmentedError> {
    terms
        .checked_add(terms.div_ceil(8))
        .map(|slots| slots.div_ceil(slots_per_page(block_bytes)))
        .ok_or(SegmentedError::AddressExhausted)
}

/// Assigns table positions to entries that arrive in digest order.
pub(super) struct Placement {
    capacity: u64,
    remaining: u64,
    next: u64,
}

impl Placement {
    pub(super) fn new(terms: u64, block_bytes: u32) -> Result<Self, SegmentedError> {
        Ok(Self {
            capacity: pages(terms, block_bytes)?
                .checked_mul(slots_per_page(block_bytes))
                .ok_or(SegmentedError::AddressExhausted)?,
            remaining: terms,
            next: 0,
        })
    }

    /// The slot of the next entry. Call this once for each of `terms` entries.
    pub(super) fn place(&mut self, digest: u64) -> u64 {
        // The product's high word is below the capacity.
        let home = ((u128::from(digest) * u128::from(self.capacity)) >> 64) as u64;
        // Leave room for the entries that follow, so the table never wraps.
        let slot = home.max(self.next).min(self.capacity - self.remaining);
        self.remaining -= 1;
        self.next = slot + 1;
        slot
    }
}

pub(super) fn encode(digest: u64, id: GlobalTermId) -> [u8; SLOT_BYTES] {
    let mut slot = [0; SLOT_BYTES];
    let (words, _) = slot.as_chunks_mut::<8>();
    words.copy_from_slice(&[digest.to_le_bytes(), format::id_bytes(id)]);
    slot
}

/// The entry of one slot, or `None` for an empty one.
pub(super) fn decode(
    slot: &[u8; SLOT_BYTES],
) -> Result<Option<(u64, GlobalTermId)>, SegmentedError> {
    if slot == &[0; SLOT_BYTES] {
        return Ok(None);
    }
    let mut input = Reader::at(slot, 0);
    Ok(Some((input.u64()?, input.id()?)))
}
