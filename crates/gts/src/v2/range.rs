// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use core::fmt;
use core::num::NonZeroU64;

use purrdf_hash::blake3::Hasher;
use purrdf_lex::cbor::head;

use super::{DIGEST_LENGTH, LinkState};

type Digest = [u8; DIGEST_LENGTH];

/// A P5 range whose first leaf commits to the segment opener.
#[derive(Clone, Debug)]
pub struct Range {
    count: NonZeroU64,
    // The leaf count's set bits select the occupied heights.
    peaks: [Digest; u64::BITS as usize],
}

/// The leaf count cannot admit another position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RangeFull;

impl fmt::Display for RangeFull {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("GTS v2 range leaf count would exceed u64::MAX")
    }
}

impl std::error::Error for RangeFull {}

impl purrdf_hash::error::StructuredError for RangeFull {
    fn visit<'error>(&'error self, visitor: &mut dyn purrdf_hash::error::ErrorVisitor<'error>) {
        visitor.variant("gts-v2-range-full");
        visitor.value(
            Some("maximum"),
            purrdf_hash::error::ErrorValue::Unsigned(u128::from(u64::MAX)),
        );
    }
}

/// The admitted claim of a commit frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommitClaim<'a> {
    /// Declared number of ordinary frames preceding the commit.
    pub count: u64,
    /// Declared root of the preceding range.
    pub root: &'a Digest,
}

/// The result of checking a commit against the observed prefix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommitCheck {
    /// Number of ordinary frames preceding the commit.
    pub actual_count: u64,
    /// The claim agrees with the observed count.
    pub count_matches: bool,
    /// The claim agrees with the root over the observed prefix.
    pub root_matches: bool,
    /// Both claims match and the commit link is linked or healed.
    pub valid: bool,
}

impl Range {
    /// Begin a range with the computed identifier of the opener.
    #[must_use]
    pub fn new(opener: &Digest) -> Self {
        let mut peaks = [[0; DIGEST_LENGTH]; u64::BITS as usize];
        peaks[0] = leaf(opener);
        Self {
            count: NonZeroU64::MIN,
            peaks,
        }
    }

    /// Count the opener and all admitted ordinary frame identifiers.
    #[must_use]
    pub const fn count(&self) -> NonZeroU64 {
        self.count
    }

    /// Append one effective identifier of an ordinary frame.
    ///
    /// # Errors
    /// Returns `RangeFull` before changing the range if its count would overflow.
    pub fn append(&mut self, identifier: &Digest) -> Result<(), RangeFull> {
        self.append_observing(identifier, |_, _, _| ())
    }

    /// Observe each merge before its two child hashes are consumed.
    pub(super) fn append_observing(
        &mut self,
        identifier: &Digest,
        observe: impl FnMut(usize, &Digest, &Digest),
    ) -> Result<(), RangeFull> {
        let next = self.count.checked_add(1).ok_or(RangeFull)?;
        carry_observing(
            &mut self.peaks,
            self.count.get(),
            0,
            leaf(identifier),
            observe,
        );
        self.count = next;
        Ok(())
    }

    /// Borrow an occupied peak without exposing the unoccupied backing slots.
    pub(super) fn peak(&self, height: u32) -> Option<&Digest> {
        let bit = 1u64.checked_shl(height)?;
        (self.count.get() & bit != 0).then(|| &self.peaks[height as usize])
    }

    /// Compute the root over the occupied peaks in descending height order.
    #[must_use]
    pub fn root(&self) -> Digest {
        peaks_root(&self.peaks, self.count.get())
    }

    /// Judge a commit against the range immediately before it.
    #[must_use]
    pub fn check_commit(&self, claim: CommitClaim<'_>, link: LinkState) -> CommitCheck {
        let actual_count = self.count.get() - 1;
        let count_matches = actual_count == claim.count;
        let root_matches = self.root() == *claim.root;
        CommitCheck {
            actual_count,
            count_matches,
            root_matches,
            valid: count_matches && root_matches && link != LinkState::Broken,
        }
    }
}

/// Collect an inclusion path during the real carry, retaining no leaf history.
#[derive(Debug)]
pub(super) struct WatchedLeaf {
    index: u64,
    siblings: Vec<Digest>,
}

impl WatchedLeaf {
    pub(super) fn new(index: u64) -> Result<Self, std::collections::TryReserveError> {
        let mut siblings = Vec::new();
        // At most one sibling and one other peak per height.
        siblings.try_reserve_exact(2 * u64::BITS as usize)?;
        Ok(Self { index, siblings })
    }

    pub(super) fn append(
        &mut self,
        range: &mut Range,
        identifier: &Digest,
    ) -> Result<(), RangeFull> {
        let position = range.count().get();
        range.append_observing(identifier, |height, left, right| {
            let span = 1u64 << height;
            let right_start = (position >> height) << height;
            let left_start = right_start - span;
            if (left_start..=position).contains(&self.index) {
                self.siblings.push(if self.index < right_start {
                    *right
                } else {
                    *left
                });
            }
        })
    }

    /// Complete the path at this extent, before the covering commit enters it.
    pub(super) fn finish(mut self, range: &Range) -> Option<Vec<Digest>> {
        if self.index >= range.count().get() {
            return None;
        }
        let mut start = 0;
        for height in (0..u64::BITS).rev() {
            if let Some(peak) = range.peak(height) {
                let end = start + (1u64 << height);
                if !(start..end).contains(&self.index) {
                    self.siblings.push(*peak);
                }
                start = end;
            }
        }
        Some(self.siblings)
    }
}

/// Append an aligned subtree with an already checked new leaf count.
pub(super) fn carry(peaks: &mut [Digest; 64], count: u64, height: u32, right: Digest) {
    carry_observing(peaks, count, height, right, |_, _, _| ());
}

fn carry_observing(
    peaks: &mut [Digest; 64],
    count: u64,
    height: u32,
    mut right: Digest,
    mut observe: impl FnMut(usize, &Digest, &Digest),
) {
    let from = height as usize;
    let to = from + (count >> height).trailing_ones() as usize;
    for (level, left) in peaks[from..to].iter().enumerate() {
        observe(from + level, left, &right);
        right = node(left, &right);
    }
    peaks[to] = right;
}

pub(super) fn peaks_root(peaks: &[Digest; 64], count: u64) -> Digest {
    let mut bits = count;
    root(
        count,
        core::iter::from_fn(|| {
            if bits == 0 {
                return None;
            }
            let height = u64::BITS - 1 - bits.leading_zeros();
            bits ^= 1 << height;
            Some(&peaks[height as usize])
        }),
    )
}

pub(super) fn root<'a>(count: u64, peaks: impl Iterator<Item = &'a Digest>) -> Digest {
    let mut hasher = Hasher::new_derive_key("gts2 range root");
    update_head(&mut hasher, head::ARRAY, 2);
    update_head(&mut hasher, head::UNSIGNED, count);
    update_head(&mut hasher, head::ARRAY, u64::from(count.count_ones()));
    for peak in peaks {
        update_digest(&mut hasher, peak);
    }
    *hasher.finalize().as_bytes()
}

pub(super) fn leaf(identifier: &Digest) -> Digest {
    let mut hasher = Hasher::new_derive_key("gts2 range leaf");
    update_head(&mut hasher, head::ARRAY, 1);
    update_digest(&mut hasher, identifier);
    *hasher.finalize().as_bytes()
}

pub(super) fn node(left: &Digest, right: &Digest) -> Digest {
    let mut hasher = Hasher::new_derive_key("gts2 range node");
    update_head(&mut hasher, head::ARRAY, 2);
    update_digest(&mut hasher, left);
    update_digest(&mut hasher, right);
    *hasher.finalize().as_bytes()
}

fn update_head(hasher: &mut Hasher, major: u8, argument: u64) {
    head::with_encoded_head(major, argument, |bytes| {
        hasher.update(bytes);
    });
}

fn update_digest(hasher: &mut Hasher, digest: &Digest) {
    update_head(hasher, head::BYTES, DIGEST_LENGTH as u64);
    hasher.update(digest);
}
