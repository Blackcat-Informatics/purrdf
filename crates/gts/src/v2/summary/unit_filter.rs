// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The binary fuse filter of a `string_index` and the keys it holds (P5-23e).
//!
//! The keys of a unit are its overlapping three-byte grams and, for each
//! complete sixteen-byte window, the least of the window's eleven six-byte
//! grams under the rank order. The filter answers whether a key may be one of
//! them: a positive for an extra key is permitted, a negative never is.

use std::collections::TryReserveError;

use super::string_index::SEGMENT_LENGTH;

/// A window of the unit and the six-byte grams inside it.
const WINDOW: usize = 16;
/// The overlapping six-byte grams of one window.
const SIX_PER_WINDOW: usize = 11;

const fn mix(x: u64, shifts: (u32, u32, u32), multipliers: (u64, u64)) -> u64 {
    let x = (x ^ (x >> shifts.0)).wrapping_mul(multipliers.0);
    let x = (x ^ (x >> shifts.1)).wrapping_mul(multipliers.1);
    x ^ (x >> shifts.2)
}

/// The rank order of six-byte grams: the `SplitMix64` finalizer.
const fn rank(key: u64) -> u64 {
    mix(
        key,
        (30, 27, 31),
        (0xbf58_476d_1ce4_e5b9, 0x94d0_49bb_1331_11eb),
    )
}

/// The hash of a key under a seed.
const fn hash(key: u64, seed: u64) -> u64 {
    mix(
        key.wrapping_add(seed),
        (33, 33, 33),
        (0xff51_afd7_ed55_8ccd, 0xc4ce_b9fe_1a85_ec53),
    )
}

const fn mulhi(x: u64, y: u64) -> u64 {
    ((x as u128 * y as u128) >> 64) as u64
}

/// The key of a gram, with its length in bits 48 and above.
fn key_of(bytes: &[u8]) -> u64 {
    let body = bytes
        .iter()
        .fold(0_u64, |value, byte| value << 8 | u64::from(*byte));
    (bytes.len() as u64) << 48 | body
}

/// Call `visit` with every key of `unit`, trigrams first, then the least
/// six-byte gram of each window; stop and return `false` at the first `false`.
/// A key can repeat.
fn visit_keys(unit: &[u8], mut visit: impl FnMut(u64) -> bool) -> bool {
    for window in unit.windows(3) {
        if !visit(key_of(window)) {
            return false;
        }
    }
    for window in unit.windows(WINDOW) {
        let least = window
            .windows(6)
            .take(SIX_PER_WINDOW)
            .map(key_of)
            .min_by_key(|key| (rank(*key), *key));
        if let Some(key) = least
            && !visit(key)
        {
            return false;
        }
    }
    true
}

/// Work charged for every possible filter test before probing a literal.
pub(in crate::v2) const fn literal_probe_work(length: usize) -> u128 {
    length.saturating_sub(2) as u128 + length.saturating_sub(WINDOW - 1) as u128
}

/// The distinct keys of a unit, in increasing order.
///
/// # Errors
/// Returns the allocator's refusal.
pub fn unit_keys(unit: &[u8]) -> Result<Vec<u64>, TryReserveError> {
    let mut keys = Vec::new();
    let trigrams = unit.len().saturating_sub(2);
    let windows = unit.len().saturating_sub(WINDOW - 1);
    keys.try_reserve_exact(trigrams + windows)?;
    visit_keys(unit, |key| {
        keys.push(key);
        true
    });
    keys.sort_unstable();
    keys.dedup();
    Ok(keys)
}

/// A built or admitted unit filter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnitFilter {
    seed: u64,
    segment_length: u64,
    segment_count: u64,
    fingerprints: Vec<u8>,
}

/// A refusal to build a filter.
#[derive(Debug)]
#[non_exhaustive]
pub enum UnitFilterError {
    /// The allocator refused the working storage.
    Allocation(TryReserveError),
    /// No seed of the bounded search produced a filter that holds every key.
    Construction,
}

impl From<TryReserveError> for UnitFilterError {
    fn from(error: TryReserveError) -> Self {
        Self::Allocation(error)
    }
}

impl core::fmt::Display for UnitFilterError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Allocation(error) => write!(f, "could not allocate the unit filter ({error})"),
            Self::Construction => f.write_str("no seed constructed a filter holding every key"),
        }
    }
}

impl std::error::Error for UnitFilterError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Allocation(error) => Some(error),
            Self::Construction => None,
        }
    }
}

impl purrdf_hash::error::StructuredError for UnitFilterError {
    purrdf_hash::error_visit! {
        Allocation(error) => "gts-v2-unit-filter-allocation" { "cause" => Cause(error) },
        Construction => "gts-v2-unit-filter-construction" {},
    }
}

/// The seeds the construction tries after the caller's, each a larger filter
/// every fourth attempt.
const ATTEMPTS: u64 = 64;

impl UnitFilter {
    /// Build the filter of the keys of `unit`, searching seeds from `seed`.
    ///
    /// The result depends only on `unit` and `seed`. A unit shorter than three
    /// bytes has no keys and gets the smallest filter.
    ///
    /// # Errors
    /// Returns the allocator's refusal or [`UnitFilterError::Construction`].
    pub fn for_unit(unit: &[u8], seed: u64) -> Result<Self, UnitFilterError> {
        let keys = unit_keys(unit)?;
        for attempt in 0..ATTEMPTS {
            let seed = seed.wrapping_add(attempt);
            let (length, count) = geometry(keys.len() as u64, attempt);
            if let Some(filter) = Self::construct(&keys, seed, length, count)? {
                return Ok(filter);
            }
        }
        Err(UnitFilterError::Construction)
    }

    /// The seed.
    #[must_use]
    pub const fn seed(&self) -> u64 {
        self.seed
    }

    /// The slots of one segment, a power of two.
    #[must_use]
    pub const fn segment_length(&self) -> u64 {
        self.segment_length
    }

    /// The segments, less the two that complete the array.
    #[must_use]
    pub const fn segment_count(&self) -> u64 {
        self.segment_count
    }

    /// The little-endian 16-bit fingerprint slots.
    #[must_use]
    pub fn fingerprints(&self) -> &[u8] {
        &self.fingerprints
    }

    fn slots(&self, hash: u64) -> [usize; 3] {
        slots_of(self.segment_length, self.segment_count, hash)
    }

    fn slot(&self, index: usize) -> u16 {
        slot_of(&self.fingerprints, index)
    }

    /// Whether `key` may be one of the keys the filter was built from.
    #[must_use]
    pub fn may_contain_key(&self, key: u64) -> bool {
        let h = hash(key, self.seed);
        let [i, j, k] = self.slots(h);
        self.slot(i) ^ self.slot(j) ^ self.slot(k) == fingerprint(h)
    }

    /// Whether `literal` may occur in the unit the filter was built from:
    /// every key of the literal alone is in the filter. A literal with no
    /// keys is not excluded.
    ///
    /// # Errors
    /// Returns the allocator's refusal.
    pub fn may_contain(&self, literal: &[u8]) -> Result<bool, TryReserveError> {
        Ok(unit_keys(literal)?
            .into_iter()
            .all(|key| self.may_contain_key(key)))
    }

    fn construct(
        keys: &[u64],
        seed: u64,
        length: u64,
        count: u64,
    ) -> Result<Option<Self>, UnitFilterError> {
        let slots = ((count + 2) * length) as usize;
        let mut filter = Self {
            seed,
            segment_length: length,
            segment_count: count,
            fingerprints: Vec::new(),
        };
        let mut counts: Vec<u32> = Vec::new();
        counts.try_reserve_exact(slots)?;
        counts.resize(slots, 0);
        let mut xors: Vec<u64> = Vec::new();
        xors.try_reserve_exact(slots)?;
        xors.resize(slots, 0);
        for key in keys {
            let h = hash(*key, seed);
            for slot in filter.slots(h) {
                counts[slot] += 1;
                xors[slot] ^= h;
            }
        }
        let mut stack: Vec<(u64, usize)> = Vec::new();
        stack.try_reserve_exact(keys.len())?;
        let mut queue: Vec<usize> = Vec::new();
        queue.try_reserve_exact(slots)?;
        queue.extend((0..slots).filter(|slot| counts[*slot] == 1));
        while let Some(slot) = queue.pop() {
            if counts[slot] != 1 {
                continue;
            }
            let h = xors[slot];
            stack.push((h, slot));
            for other in filter.slots(h) {
                counts[other] -= 1;
                xors[other] ^= h;
                if other != slot && counts[other] == 1 {
                    queue.push(other);
                }
            }
        }
        if stack.len() != keys.len() {
            return Ok(None);
        }
        let mut values: Vec<u16> = Vec::new();
        values.try_reserve_exact(slots)?;
        values.resize(slots, 0);
        for (h, slot) in stack.into_iter().rev() {
            let [i, j, k] = filter.slots(h);
            let others = [i, j, k]
                .into_iter()
                .filter(|other| *other != slot)
                .fold(0, |sum, other| sum ^ values[other]);
            values[slot] = fingerprint(h) ^ others;
        }
        filter.fingerprints.try_reserve_exact(slots * 2)?;
        for value in values {
            filter.fingerprints.extend_from_slice(&value.to_le_bytes());
        }
        let holds = keys.iter().all(|key| filter.may_contain_key(*key));
        Ok(holds.then_some(filter))
    }
}

fn slots_of(length: u64, count: u64, hash: u64) -> [usize; 3] {
    let i = mulhi(hash, count * length);
    let j = (i + length) ^ ((hash >> 18) & (length - 1));
    let k = (i + 2 * length) ^ (hash & (length - 1));
    [i as usize, j as usize, k as usize]
}

fn slot_of(fingerprints: &[u8], index: usize) -> u16 {
    let at = index * 2;
    u16::from_le_bytes([fingerprints[at], fingerprints[at + 1]])
}

/// Whether every key of `unit` is in the filter that the admitted
/// `string_index` payload `[seed, segment_length, segment_count,
/// fingerprints]` holds, tested over the payload's own bytes. `None` when the
/// payload is not that record. Allocates nothing.
pub(in crate::v2) fn payload_holds_unit(payload: &[u8], unit: &[u8]) -> Option<bool> {
    let mut fields = crate::v2::fields::Fields::new(payload);
    fields.record(4).ok()?;
    let seed = fields.uint().ok()?;
    let length = fields.uint().ok()?;
    let count = fields.uint().ok()?;
    let fingerprints = fields.bytes().ok()?;
    let slots = (count.checked_add(2)?).checked_mul(length)?;
    if !length.is_power_of_two() || fingerprints.len() as u64 != slots.checked_mul(2)? {
        return None;
    }
    Some(visit_keys(unit, |key| {
        let h = hash(key, seed);
        let [i, j, k] = slots_of(length, count, h);
        slot_of(fingerprints, i) ^ slot_of(fingerprints, j) ^ slot_of(fingerprints, k)
            == fingerprint(h)
    }))
}

/// The low sixteen bits of `h XOR (h >> 32)`.
const fn fingerprint(h: u64) -> u16 {
    (h ^ (h >> 32)) as u16
}

/// The segment length and count for `keys` keys at an attempt: roughly one
/// and an eighth slots per key, more every fourth attempt.
fn geometry(keys: u64, attempt: u64) -> (u64, u64) {
    let bits = u64::from(keys.max(1).ilog2());
    let exponent = (bits * 23 / 40 + 2).clamp(
        u64::from(SEGMENT_LENGTH.0.ilog2()),
        u64::from(SEGMENT_LENGTH.1.ilog2()),
    );
    let length = 1_u64 << exponent;
    let capacity = keys * (9 + attempt / 4) / 8 + 32;
    let count = capacity.div_ceil(length).saturating_sub(2).max(1);
    (length, count)
}
