// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The writer half of same-segment payload references (P1 §3.1a): a
//! bounded index of earlier direct payloads, compared byte for byte before
//! a repeat is written as a `stored_reference`, and an optional blocked
//! Bloom filter that answers most first occurrences before the lookup of a
//! repeat.

use std::collections::TryReserveError;

use crate::FastMap;
use crate::v2::stored_reference::eligible_type;
use crate::v2::{DIGEST_LENGTH, FrameType};

use super::COMPRESSION_THRESHOLD;

/// The election of payload references for one segment and the bounds of
/// the writer's reuse index.
///
/// The index holds one entry per distinct eligible payload, with a copy of
/// its bytes for the comparison that precedes every reuse. It stops taking
/// entries at either bound and never fails there: a payload it cannot hold
/// is written directly, as are its later repeats. A payload shorter than
/// the compression threshold of 64 bytes is never indexed or referenced,
/// because its direct form is no larger than a reference.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PayloadReuse {
    entries: usize,
    bytes: u64,
    filter_budget: u64,
    consult_filter: bool,
}

impl PayloadReuse {
    /// The false-positive rate the summary filter is sized for when its
    /// byte budget allows: one probe in a hundred for an absent payload.
    pub const FILTER_FALSE_POSITIVE_TARGET: f64 = 0.01;

    /// Index at most `entries` distinct payloads with `bytes` bytes for their
    /// copies and any filter reservation. Bounds of zero elect references
    /// and reuse nothing, which writes the direct form under the same opener.
    ///
    /// The index's table slots are outside `bytes` and are reported with
    /// the copies by [`super::SegmentWriter::reuse_retained`]. By default,
    /// there is no filter reservation.
    #[must_use]
    pub const fn new(entries: usize, bytes: u64) -> Self {
        Self {
            entries,
            bytes,
            filter_budget: 0,
            consult_filter: false,
        }
    }

    /// Consult a cache-blocked Bloom filter of at most `budget` bytes before
    /// the lookup of each repeat.
    ///
    /// Each payload sets its bits inside one 64-byte block chosen by a mask
    /// of its digest, so a test reads one cache line. The block count is the
    /// smallest power of two whose layout meets
    /// [`Self::FILTER_FALSE_POSITIVE_TARGET`] at the `entries` bound, and at
    /// most the largest that fits both `budget` and the index's byte bound;
    /// the hash count is the best for that layout. The chosen layout's bytes
    /// reduce the capacity for payload copies. Compare output with
    /// [`Self::with_filter_reservation`] at the same budget to keep the same
    /// insertion limit. A capped budget below 64 bytes keeps no filter.
    #[must_use]
    pub const fn with_filter(mut self, budget: u64) -> Self {
        self.filter_budget = budget;
        self.consult_filter = true;
        self
    }

    /// Reserve the same bytes as [`Self::with_filter`] at `budget` without
    /// allocating or consulting a filter. Both settings index the same
    /// payloads and produce identical bytes.
    #[must_use]
    pub const fn with_filter_reservation(mut self, budget: u64) -> Self {
        self.filter_budget = budget;
        self.consult_filter = false;
        self
    }

    /// The summary filter this election keeps, if any.
    #[must_use]
    pub fn filter_layout(self) -> Option<FilterLayout> {
        if self.consult_filter {
            self.reserved_filter_layout()
        } else {
            None
        }
    }

    fn reserved_filter_layout(self) -> Option<FilterLayout> {
        FilterLayout::plan(self.entries, self.filter_budget.min(self.bytes))
    }
}

/// The layout of a writer's summary filter: its size, its hash count and
/// the false-positive rate that layout gives at the index's entry bound.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub struct FilterLayout {
    /// Retained bytes: a power of two count of 64-byte blocks.
    pub bytes: u64,
    /// Bits each payload sets inside its block.
    pub hashes: u32,
    /// The expected rate of positive answers for absent payloads once the
    /// index holds its entry bound, for this blocked layout.
    pub expected_false_positive_rate: f64,
}

/// Bits in one 64-byte filter block.
const BLOCK_BITS: u32 = 512;
/// A 512-bit block holds eight words.
const BLOCK_WORDS: usize = 8;
/// Bit positions come from the 24 digest bytes after the block word, nine
/// bits each.
const MAX_HASHES: u32 = 16;
/// A mean load above this many entries per block leaves no bit clear.
const SATURATED_LOAD: f64 = 4096.0;

impl FilterLayout {
    fn plan(entries: usize, budget: u64) -> Option<Self> {
        let most = budget / 64;
        if most == 0 {
            return None;
        }
        let most = 1_u64 << most.ilog2();
        let mut blocks = 1_u64;
        loop {
            let (hashes, rate) = best_hashes(entries, blocks);
            if rate <= PayloadReuse::FILTER_FALSE_POSITIVE_TARGET || blocks == most {
                return Some(Self {
                    bytes: blocks * 64,
                    hashes,
                    expected_false_positive_rate: rate,
                });
            }
            blocks *= 2;
        }
    }
}

/// The hash count with the lowest false-positive rate for `entries` keys in
/// `blocks` blocks of 512 bits, and that rate.
///
/// The classic Bloom estimate assumes keys spread over the whole array; in a
/// blocked filter the keys of one block follow a Poisson law of mean
/// `entries / blocks`, and a block holding `i` keys answers a false
/// positive with probability `(1 - (1 - 1/512)^(k i))^k`. The rate is that
/// probability weighted by the law.
#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "a sizing estimate: entry and block counts far beyond 2^52 saturate the filter, \
              and the summation bound is a small positive count"
)]
fn best_hashes(entries: usize, blocks: u64) -> (u32, f64) {
    let load = entries as f64 / blocks as f64;
    if load > SATURATED_LOAD {
        return (1, 1.0);
    }
    let keep = 1.0 - 1.0 / f64::from(BLOCK_BITS);
    // The law's mass beyond twelve deviations above its mean is negligible;
    // the load is at most `SATURATED_LOAD`, so the bound fits a `u32`.
    let upper = 12.0f64.mul_add(load.sqrt(), load) as u32 + 32;
    let mut best = (1, 1.0);
    for hashes in 1..=MAX_HASHES {
        let k = f64::from(hashes);
        let mut rate = 0.0;
        let mut log_weight = -load;
        for held in 0..=upper {
            let held = f64::from(held);
            if held > 0.0 {
                log_weight += load.ln() - held.ln();
            }
            rate = log_weight
                .exp()
                .mul_add((1.0 - keep.powf(k * held)).powf(k), rate);
        }
        if rate < best.1 {
            best = (hashes, rate);
        }
    }
    best
}

/// The work a writer's reuse index has done.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ReuseCounters {
    /// Eligible payloads offered to the index.
    pub offered: u64,
    /// Index probes made: the lookup of a repeat, which the filter avoids for
    /// a first occurrence, and the probes that guard the indexing of a
    /// written frame.
    pub lookups: u64,
    /// Payloads written as references.
    pub reused: u64,
    /// Decoded bytes of the payloads written as references: bytes neither
    /// compressed nor stored.
    pub reused_bytes: u64,
    /// Probes whose candidate differed byte for byte: written directly.
    pub collisions: u64,
    /// Payloads not indexed because a bound was reached.
    pub not_indexed: u64,
    /// Filter positives for a payload the index does not hold. Each costs
    /// one probe and writes the payload directly.
    pub filter_false_positives: u64,
}

/// The bytes a writer's reuse election retains.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ReuseRetained {
    /// The summary filter's blocks.
    pub filter_bytes: u64,
    /// The index's payload copies and its table's reserved slots.
    pub index_bytes: u64,
}

struct Candidate {
    position: u64,
    bytes: Box<[u8]>,
}

/// The cache-blocked summary filter.
struct Filter {
    words: Box<[u64]>,
    mask: u64,
    hashes: u32,
}

impl Filter {
    fn new(layout: Option<FilterLayout>) -> Result<Self, TryReserveError> {
        let Some(layout) = layout else {
            return Ok(Self {
                words: Box::default(),
                mask: 0,
                hashes: 0,
            });
        };
        let blocks = layout.bytes / 64;
        let words = usize::try_from(blocks)
            .unwrap_or(usize::MAX)
            .saturating_mul(BLOCK_WORDS);
        let mut filter = Vec::new();
        filter.try_reserve_exact(words)?;
        filter.resize(words, 0);
        Ok(Self {
            words: filter.into_boxed_slice(),
            mask: blocks - 1,
            hashes: layout.hashes,
        })
    }

    const fn active(&self) -> bool {
        !self.words.is_empty()
    }

    /// The block of a digest, by a mask of its first word, and its bit
    /// positions, nine bits each from the bytes that follow.
    fn probes(&self, digest: &[u8; DIGEST_LENGTH]) -> (usize, impl Iterator<Item = u32> + use<>) {
        let mut word = [0; 8];
        word.copy_from_slice(&digest[..8]);
        // The mask keeps the block below the filter's block count, which is
        // a `usize` length divided by eight.
        let block = usize::try_from(u64::from_le_bytes(word) & self.mask).unwrap_or(0);
        let digest = *digest;
        let bits = (0..self.hashes).map(move |index| {
            let at = 64 + index * 9;
            let byte = (at / 8) as usize;
            let pair = u32::from(digest[byte]) | (u32::from(digest[byte + 1]) << 8);
            (pair >> (at % 8)) & (BLOCK_BITS - 1)
        });
        (block * BLOCK_WORDS, bits)
    }

    fn admits(&self, digest: &[u8; DIGEST_LENGTH]) -> bool {
        if !self.active() {
            return true;
        }
        let (start, mut bits) = self.probes(digest);
        let block = &self.words[start..][..BLOCK_WORDS];
        bits.all(|bit| block[bit as usize / 64] & (1 << (bit % 64)) != 0)
    }

    fn insert(&mut self, digest: &[u8; DIGEST_LENGTH]) {
        if !self.active() {
            return;
        }
        let (start, bits) = self.probes(digest);
        let block = &mut self.words[start..][..BLOCK_WORDS];
        for bit in bits {
            block[bit as usize / 64] |= 1 << (bit % 64);
        }
    }

    fn bytes(&self) -> u64 {
        self.words.len() as u64 * 8
    }
}

/// The bounded index of one segment's direct payloads.
pub(super) struct ReuseIndex {
    entries: usize,
    copy_limit: u64,
    held_bytes: u64,
    map: FastMap<(u8, u64), Candidate>,
    filter: Filter,
    counters: ReuseCounters,
}

impl core::fmt::Debug for ReuseIndex {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ReuseIndex")
            .field("entry_limit", &self.entries)
            .field("copy_limit", &self.copy_limit)
            .field("entries", &self.map.len())
            .field("held_bytes", &self.held_bytes)
            .field("counters", &self.counters)
            .finish_non_exhaustive()
    }
}

/// The index key of a payload: its frame type and the first eight bytes of
/// its payload digest. Equal keys are compared byte for byte before reuse.
fn key(frame_type: FrameType, digest: &[u8; DIGEST_LENGTH]) -> (u8, u64) {
    let mut word = [0; 8];
    word.copy_from_slice(&digest[..8]);
    (frame_type as u8, u64::from_le_bytes(word))
}

/// Whether a payload of `frame_type` may be referenced: an eligible type
/// and at least the compression threshold of bytes.
fn reusable(frame_type: FrameType, payload: &[u8]) -> bool {
    payload.len() >= COMPRESSION_THRESHOLD && eligible_type(frame_type as u64)
}

impl ReuseIndex {
    /// An empty index under `limits`, with filter blocks allocated when used.
    ///
    /// # Errors
    /// Returns the allocator's refusal of the filter.
    pub(super) fn new(limits: PayloadReuse) -> Result<Self, TryReserveError> {
        let layout = limits.reserved_filter_layout();
        let copy_limit = limits.bytes - layout.map_or(0, |layout| layout.bytes);
        let filter = Filter::new(layout.filter(|_| limits.consult_filter))?;
        Ok(Self {
            entries: limits.entries,
            copy_limit,
            held_bytes: 0,
            map: FastMap::default(),
            filter,
            counters: ReuseCounters::default(),
        })
    }

    /// [`Self::new`], boxed for a writer.
    ///
    /// # Errors
    /// Returns the allocator's refusal of the filter or the box.
    pub(super) fn boxed(limits: PayloadReuse) -> Result<Box<Self>, std::io::Error> {
        let index = Self::new(limits).map_err(std::io::Error::other)?;
        purrdf_lex::allocation::try_boxed(index).map_err(std::io::Error::other)
    }

    pub(super) const fn counters(&self) -> ReuseCounters {
        self.counters
    }

    pub(super) fn retained(&self) -> ReuseRetained {
        let slot = size_of::<((u8, u64), Candidate)>() as u64;
        ReuseRetained {
            filter_bytes: self.filter.bytes(),
            index_bytes: self.held_bytes + self.map.capacity() as u64 * slot,
        }
    }

    fn has_room(&self, length: u64) -> bool {
        self.map.len() < self.entries && length <= self.copy_limit - self.held_bytes
    }

    /// The ordinary position of an earlier direct frame of `frame_type`
    /// whose decoded bytes equal `payload`, when the index holds one.
    pub(super) fn find(
        &mut self,
        frame_type: FrameType,
        digest: &[u8; DIGEST_LENGTH],
        payload: &[u8],
    ) -> Option<u64> {
        if !reusable(frame_type, payload) {
            return None;
        }
        self.counters.offered += 1;
        if !self.filter.admits(digest) {
            return None;
        }
        self.counters.lookups += 1;
        let Some(candidate) = self.map.get(&key(frame_type, digest)) else {
            self.counters.filter_false_positives += u64::from(self.filter.active());
            return None;
        };
        if *candidate.bytes == *payload {
            Some(candidate.position)
        } else {
            self.counters.collisions += 1;
            None
        }
    }

    /// Prepare to index `payload` once its direct frame is written: the
    /// copy of its bytes, or `None` when it is ineligible, already keyed or
    /// beyond a bound.
    ///
    /// # Errors
    /// Returns the allocator's refusal of the copy or the index slot.
    pub(super) fn prepare(
        &mut self,
        frame_type: FrameType,
        digest: &[u8; DIGEST_LENGTH],
        payload: &[u8],
    ) -> Result<Option<Prepared>, TryReserveError> {
        if !reusable(frame_type, payload) {
            return Ok(None);
        }
        let key = key(frame_type, digest);
        self.counters.lookups += 1;
        if self.map.contains_key(&key) {
            return Ok(None);
        }
        let length = payload.len() as u64;
        if !self.has_room(length) {
            self.counters.not_indexed += 1;
            return Ok(None);
        }
        self.map.try_reserve(1)?;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(payload.len())?;
        bytes.extend_from_slice(payload);
        Ok(Some(Prepared {
            key,
            digest: *digest,
            bytes: bytes.into_boxed_slice(),
        }))
    }

    /// Count a payload whose reference frame was written.
    pub(super) const fn count_reused(&mut self, length: usize) {
        self.counters.reused += 1;
        self.counters.reused_bytes += length as u64;
    }

    /// Index a written direct frame at its ordinary `position`. Frames
    /// written between [`Self::prepare`] and this call, such as a commit
    /// that the frame's write triggered, can take the room the preparation
    /// saw, so the bounds are judged again and a payload past them is not
    /// indexed.
    pub(super) fn insert(&mut self, prepared: Prepared, position: u64) {
        let length = prepared.bytes.len() as u64;
        self.counters.lookups += 1;
        if self.map.contains_key(&prepared.key) {
            return;
        }
        if !self.has_room(length) || self.map.try_reserve(1).is_err() {
            self.counters.not_indexed += 1;
            return;
        }
        self.held_bytes += length;
        self.filter.insert(&prepared.digest);
        self.map.insert(
            prepared.key,
            Candidate {
                position,
                bytes: prepared.bytes,
            },
        );
    }
}

/// A payload copy and slot made ready before its frame is written.
pub(super) struct Prepared {
    key: (u8, u64),
    digest: [u8; DIGEST_LENGTH],
    bytes: Box<[u8]>,
}

#[cfg(test)]
mod tests {
    use super::{FilterLayout, PayloadReuse, ReuseIndex, key};
    use crate::v2::FrameType;

    fn payload(fill: u8) -> [u8; 64] {
        [fill; 64]
    }

    /// A candidate whose key matches but whose bytes differ is never
    /// reused: equal keys are compared byte for byte.
    #[test]
    fn a_key_collision_is_written_in_full() {
        let mut index = ReuseIndex::new(PayloadReuse::new(4, 1 << 10)).unwrap();
        let digest = [7; 32];
        let first = index
            .prepare(FrameType::Chunk, &digest, &payload(1))
            .unwrap()
            .unwrap();
        index.insert(first, 0);
        assert_eq!(index.find(FrameType::Chunk, &digest, &payload(2)), None);
        assert_eq!(index.find(FrameType::Chunk, &digest, &payload(1)), Some(0));
        assert_eq!(index.counters().collisions, 1);
        assert_eq!(
            key(FrameType::Quads, &digest).1,
            key(FrameType::Chunk, &digest).1
        );
        assert_eq!(index.find(FrameType::Quads, &digest, &payload(1)), None);
    }

    /// At either bound the index keeps writing: it takes no new entry and
    /// counts the payload, while existing entries still resolve.
    #[test]
    fn a_full_index_declines_without_failing() {
        let mut index = ReuseIndex::new(PayloadReuse::new(1, 1 << 10)).unwrap();
        let held = index
            .prepare(FrameType::Chunk, &[1; 32], &payload(1))
            .unwrap()
            .unwrap();
        index.insert(held, 0);
        assert!(
            index
                .prepare(FrameType::Chunk, &[2; 32], &payload(2))
                .unwrap()
                .is_none()
        );
        let mut bytes = ReuseIndex::new(PayloadReuse::new(8, 64)).unwrap();
        assert!(
            bytes
                .prepare(FrameType::Chunk, &[3; 32], &[3; 65])
                .unwrap()
                .is_none()
        );
        assert!(
            bytes
                .prepare(FrameType::Chunk, &[3; 32], &payload(3))
                .unwrap()
                .is_some()
        );
        assert_eq!(index.counters().not_indexed, 1);
        assert_eq!(index.find(FrameType::Chunk, &[1; 32], &payload(1)), Some(0));
    }

    /// A payload prepared within the bounds is not indexed when frames
    /// written before its insertion filled them, so neither bound is
    /// exceeded; one inserted while room remains is indexed.
    #[test]
    fn an_insertion_judges_the_bounds_again() {
        let mut entries = ReuseIndex::new(PayloadReuse::new(1, 1 << 10)).unwrap();
        let first = entries
            .prepare(FrameType::Chunk, &[1; 32], &payload(1))
            .unwrap()
            .unwrap();
        let second = entries
            .prepare(FrameType::Chunk, &[2; 32], &payload(2))
            .unwrap()
            .unwrap();
        entries.insert(second, 1);
        entries.insert(first, 0);
        assert_eq!(entries.counters().not_indexed, 1);
        assert_eq!(entries.find(FrameType::Chunk, &[1; 32], &payload(1)), None);
        assert_eq!(
            entries.find(FrameType::Chunk, &[2; 32], &payload(2)),
            Some(1)
        );

        let mut bytes =
            ReuseIndex::new(PayloadReuse::new(8, 192).with_filter_reservation(64)).unwrap();
        let small = bytes
            .prepare(FrameType::Chunk, &[3; 32], &payload(3))
            .unwrap()
            .unwrap();
        let large = bytes
            .prepare(FrameType::Chunk, &[4; 32], &[4; 128])
            .unwrap()
            .unwrap();
        bytes.insert(large, 0);
        bytes.insert(small, 1);
        assert_eq!(bytes.counters().not_indexed, 1);
        assert_eq!(bytes.held_bytes, 128);
        assert_eq!(bytes.find(FrameType::Chunk, &[4; 32], &[4; 128]), Some(0));
    }

    /// A payload below the compression threshold is neither indexed nor
    /// offered, so its repeats stay direct; one of exactly 64 bytes is.
    #[test]
    fn payloads_below_the_compression_threshold_are_never_referenced() {
        let mut index = ReuseIndex::new(PayloadReuse::new(8, 1 << 10)).unwrap();
        assert!(
            index
                .prepare(FrameType::Chunk, &[4; 32], &[4; 63])
                .unwrap()
                .is_none()
        );
        assert_eq!(index.find(FrameType::Chunk, &[4; 32], &[4; 63]), None);
        assert_eq!(index.counters().offered, 0);
        let at_threshold = index
            .prepare(FrameType::Chunk, &[5; 32], &payload(5))
            .unwrap()
            .unwrap();
        index.insert(at_threshold, 3);
        assert_eq!(index.find(FrameType::Chunk, &[5; 32], &payload(5)), Some(3));
    }

    /// A writer stores a repeat below the threshold in full and one at it as
    /// a reference: the 63-byte segment is the direct one byte for byte, and
    /// both read back with every payload verified.
    #[test]
    fn a_writer_references_a_repeat_only_from_the_threshold() {
        use crate::v2::writer::{SegmentWriter, head};
        use crate::v2::{PayloadOutcome, ReadCapacity, ReadGraph, read};
        let write = |length: usize, reuse: PayloadReuse| {
            let mut writer = SegmentWriter::new_reusing(Vec::new(), reuse).unwrap();
            let payload = vec![0x2a; length];
            let unit = crate::v2::rdf::unit_digest(&payload);
            for _ in 0..2 {
                writer
                    .append(FrameType::Chunk, &payload, |out| {
                        head::write_head(out, head::ARRAY, 1)?;
                        head::write_bytes(out, &unit)
                    })
                    .unwrap();
            }
            let reused = writer.reuse_counters().unwrap().reused;
            (writer.into_inner(), reused)
        };
        let elected = PayloadReuse::new(8, 1 << 10);
        for (length, referenced) in [(63, false), (64, true)] {
            let (bytes, reused) = write(length, elected);
            let (direct, _) = write(length, PayloadReuse::new(0, 0));
            assert_eq!(reused, u64::from(referenced), "{length}");
            assert_eq!(bytes == direct, !referenced, "{length}");
            let ReadGraph::Second(graph) = read(&bytes, ReadCapacity::default()).unwrap() else {
                panic!("generation two");
            };
            let [first, second] = graph.frame_wire.as_slice() else {
                panic!("two frames");
            };
            assert!(
                [first, second]
                    .iter()
                    .all(|f| f.payload == PayloadOutcome::Verified)
            );
            // A reference stores the empty byte string, one byte.
            assert_eq!(second.payload_length == 1, referenced, "{length}");
        }
    }

    /// The filter has a power of two count of blocks within the smaller of
    /// its budget and the index's byte bound, holds those bytes against the
    /// bound, and grows only until its layout meets the target.
    #[test]
    fn the_filter_layout_fits_its_budget_and_meets_the_target_when_it_can() {
        let target = PayloadReuse::FILTER_FALSE_POSITIVE_TARGET;
        let roomy = PayloadReuse::new(1000, 1 << 20)
            .with_filter(1 << 16)
            .filter_layout()
            .unwrap();
        assert!(roomy.bytes.is_power_of_two() && roomy.bytes <= 1 << 16);
        assert!(roomy.expected_false_positive_rate <= target, "{roomy:?}");
        let halved = FilterLayout::plan(1000, roomy.bytes / 2).unwrap();
        assert!(halved.expected_false_positive_rate > target, "{halved:?}");
        // A budget that is not a power of two of blocks rounds down.
        let tight = PayloadReuse::new(1000, 1 << 20).with_filter(200);
        assert_eq!(tight.filter_layout().unwrap().bytes, 128);
        assert!(tight.filter_layout().unwrap().expected_false_positive_rate > target);
        // The index's byte bound caps the filter and the reserved layout
        // reduces the room for payload copies.
        let capped = PayloadReuse::new(1000, 300).with_filter(1 << 16);
        assert_eq!(capped.filter_layout().unwrap().bytes, 256);
        let mut index = ReuseIndex::new(capped).unwrap();
        assert_eq!(index.retained().filter_bytes, 256);
        assert!(
            index
                .prepare(FrameType::Chunk, &[6; 32], &payload(6))
                .unwrap()
                .is_none()
        );
        let exact = PayloadReuse::new(1000, 320).with_filter(1 << 16);
        assert_eq!(exact.filter_layout().unwrap().bytes, 256);
        assert!(
            ReuseIndex::new(exact)
                .unwrap()
                .prepare(FrameType::Chunk, &[6; 32], &payload(6))
                .unwrap()
                .is_some()
        );
        assert_eq!(
            PayloadReuse::new(1000, 1 << 20)
                .with_filter(63)
                .filter_layout(),
            None
        );
    }

    /// A filter positive for a payload the index does not hold costs one
    /// probe, is counted, and leaves the payload to be written in full.
    #[test]
    fn a_forced_filter_false_positive_probes_and_reuses_nothing() {
        let reuse = PayloadReuse::new(16, 1 << 12).with_filter(64);
        let mut index = ReuseIndex::new(reuse).unwrap();
        let held = [9; 32];
        let prepared = index
            .prepare(FrameType::Chunk, &held, &payload(9))
            .unwrap()
            .unwrap();
        index.insert(prepared, 0);
        // One block: the block word differs, every bit position agrees, so
        // the filter answers positive for a key the index lacks.
        let mut absent = held;
        absent[0] ^= 0xff;
        let before = index.counters().lookups;
        assert_eq!(index.find(FrameType::Chunk, &absent, &payload(8)), None);
        let counters = index.counters();
        assert_eq!(
            (
                counters.lookups - before,
                counters.filter_false_positives,
                counters.reused
            ),
            (1, 1, 0)
        );
        // An absent digest whose bits differ is answered without a lookup of
        // a repeat; indexing the written frame then probes twice, counted.
        let clear = [0x5a; 32];
        let before = index.counters().lookups;
        assert_eq!(index.find(FrameType::Chunk, &clear, &payload(7)), None);
        assert_eq!(index.counters().lookups, before);
        let prepared = index
            .prepare(FrameType::Chunk, &clear, &payload(7))
            .unwrap()
            .unwrap();
        index.insert(prepared, 1);
        assert_eq!(
            index.counters().lookups - before,
            2,
            "the preparation and the insertion each probe the table, counted"
        );
        assert_eq!(index.find(FrameType::Chunk, &held, &payload(9)), Some(0));
    }
}
