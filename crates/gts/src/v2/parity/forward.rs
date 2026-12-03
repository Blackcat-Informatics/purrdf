// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::collections::TryReserveError;

use purrdf_hash::blake3::Hasher;
use purrdf_lex::allocation::try_boxed;

use super::{
    DATA_COLUMNS, DATA_MASKS, Geometry, MASK_WIDTH, MAX_SHARD_BYTES, ParityMismatches,
    ParitySpanLength, ParityTable, SHARD_DIGEST_BYTES, SPAN_BYTES, ZERO_PADDING, shard_hasher,
};

const HASHED_SPAN_THRESHOLD: usize = DATA_COLUMNS * MAX_SHARD_BYTES;

type ShardDigest = [u8; SHARD_DIGEST_BYTES];

/// Evidence for the current logical span and the completed spans reached
/// by its most recent nontransparent item.
#[derive(Debug)]
pub(in crate::v2) struct SpanHistory<'a> {
    limit: u64,
    position: u64,
    settled_position: u64,
    last_start: u64,
    last_offset: u64,
    protected_end: u64,
    tail_offset: u64,
    saw_parity: bool,
    open: Span<'a>,
    waiting: Vec<Span<'a>>,
    borrowed_waiting: &'a [Span<'a>],
    borrowed_failed: Vec<[u64; DATA_MASKS]>,
}

/// End of a segment beyond the last used parity span.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct UnprotectedTail {
    /// File-relative start of the unprotected bytes.
    pub offset: u64,
    /// Logical number of unprotected bytes.
    pub length: u64,
}

#[derive(Debug)]
struct Span<'a> {
    start: u64,
    length: usize,
    data: SpanData<'a>,
    failed: [u64; DATA_MASKS],
}

impl Span<'_> {
    const fn new(start: u64) -> Self {
        Self {
            start,
            length: 0,
            data: SpanData::new(),
            failed: [0; DATA_MASKS],
        }
    }

    fn geometry(&self) -> Geometry {
        Geometry::for_span(self.start, self.start + self.length as u64)
            .expect("the caller established a nonempty span within its size ceiling")
    }

    fn record(&mut self, bytes: &[u8]) -> Result<(), TryReserveError> {
        let previous_width = (self.length != 0).then(|| self.geometry().shard_bytes);
        self.data.record(bytes)?;
        self.length += bytes.len();
        if let Some(previous) = previous_width {
            let width = self.geometry().shard_bytes;
            if previous != width {
                let factor = width / previous;
                let flags = core::mem::replace(&mut self.failed, [0; DATA_MASKS]);
                for (block, mut remaining) in flags.into_iter().enumerate() {
                    while remaining != 0 {
                        let bit = remaining.trailing_zeros() as usize;
                        let index = (block * MASK_WIDTH + bit) / factor;
                        self.failed[index / MASK_WIDTH] |= 1 << (index % MASK_WIDTH);
                        remaining &= remaining - 1;
                    }
                }
            }
        }
        Ok(())
    }

    fn fail(&mut self, start: u64, through: u64) {
        Self::mark_failed(self.start, self.length, &mut self.failed, start, through);
    }

    fn mark_failed(
        span_start: u64,
        length: usize,
        failed: &mut [u64; DATA_MASKS],
        start: u64,
        through: u64,
    ) {
        let span_end = span_start + length as u64;
        let end = through.min(span_end);
        let start = start.max(span_start);
        if start >= end {
            return;
        }
        let width = Geometry::for_span(span_start, span_end)
            .expect("the failed range overlaps the span")
            .shard_bytes;
        let first = (start - span_start) as usize / width;
        let last = (end - span_start - 1) as usize / width;
        for index in first..=last {
            failed[index / MASK_WIDTH] |= 1 << (index % MASK_WIDTH);
        }
    }
}

impl SpanHistory<'_> {
    pub(in crate::v2) fn snapshot(&self) -> Result<SpanHistory<'_>, TryReserveError> {
        debug_assert!(self.borrowed_waiting.is_empty());
        let mut borrowed_failed = Vec::new();
        borrowed_failed.try_reserve_exact(self.waiting.len())?;
        borrowed_failed.extend(self.waiting.iter().map(|span| span.failed));
        Ok(SpanHistory {
            open: Span {
                data: self.open.data.snapshot()?,
                ..self.open
            },
            waiting: Vec::new(),
            borrowed_waiting: &self.waiting,
            borrowed_failed,
            ..*self
        })
    }

    /// Start the ordinary branch while a frame's transparency flag is in flight.
    /// Beginning an ordinary item retires all previous waiting spans.
    pub(in crate::v2) fn ordinary_branch(
        &self,
        offset: u64,
    ) -> Result<SpanHistory<'static>, TryReserveError> {
        let mut branch = SpanHistory {
            open: Span {
                data: self.open.data.owned_open()?,
                ..self.open
            },
            waiting: Vec::new(),
            borrowed_waiting: &[],
            borrowed_failed: Vec::new(),
            ..*self
        };
        branch.begin_item(offset);
        Ok(branch)
    }

    pub(in crate::v2) const fn new(limit: u64, opener_length: u64) -> Self {
        Self {
            limit,
            position: 0,
            settled_position: 0,
            last_start: 0,
            last_offset: 0,
            protected_end: opener_length,
            tail_offset: 0,
            saw_parity: false,
            open: Span::new(0),
            waiting: Vec::new(),
            borrowed_waiting: &[],
            borrowed_failed: Vec::new(),
        }
    }

    pub(in crate::v2) fn begin_item(&mut self, offset: u64) {
        self.waiting.clear();
        self.borrowed_waiting = &[];
        self.borrowed_failed.clear();
        self.last_start = self.position;
        self.last_offset = offset;
        if self.position == self.protected_end {
            self.tail_offset = offset;
        }
    }

    pub(in crate::v2) const fn position(&self) -> u64 {
        self.position
    }

    pub(in crate::v2) fn judged_parity(&mut self) {
        self.saw_parity = true;
    }

    pub(in crate::v2) fn use_span(&mut self, end: u64) {
        debug_assert!(self.last_start < end && end <= self.position);
        if end > self.protected_end {
            self.protected_end = end;
            self.tail_offset = self.last_offset + (end - self.last_start);
        }
    }

    pub(in crate::v2) fn unprotected_tail(&self) -> Option<UnprotectedTail> {
        self.unprotected_tail_with_suffix(None)
    }

    /// An accepted resync can close the span with an undelimitable region.
    /// No later parity frame can protect this suffix, so its bytes need not
    /// be retained or hashed to determine the tail.
    pub(in crate::v2) fn unprotected_tail_with_suffix(
        &self,
        suffix: Option<(u64, u64)>,
    ) -> Option<UnprotectedTail> {
        if !self.saw_parity {
            return None;
        }
        if self.settled_position > self.protected_end {
            return Some(UnprotectedTail {
                offset: self.tail_offset,
                length: self.settled_position - self.protected_end
                    + suffix.map_or(0, |(_, length)| length),
            });
        }
        suffix.map(|(offset, length)| UnprotectedTail { offset, length })
    }

    pub(in crate::v2) fn advance(&mut self, mut bytes: &[u8]) -> Result<(), TryReserveError> {
        while !bytes.is_empty() {
            let length = (SPAN_BYTES - self.open.length).min(bytes.len());
            let (prefix, rest) = bytes.split_at(length);
            self.open.record(prefix)?;
            self.position += length as u64;
            bytes = rest;
            let oversized = self.position - self.last_start > self.limit;
            if oversized {
                self.waiting.clear();
                self.borrowed_waiting = &[];
                self.borrowed_failed.clear();
            }
            if self.open.length == SPAN_BYTES {
                let completed = core::mem::replace(&mut self.open, Span::new(self.position));
                if !oversized {
                    self.waiting.try_reserve(1)?;
                    self.waiting.push(completed);
                }
            }
        }
        Ok(())
    }

    pub(in crate::v2) fn finish_item(&mut self, passes: bool) {
        self.settle_item(self.last_start, self.position, passes);
    }

    /// Settle a frame whose bytes have already entered the span. Its
    /// nontransparent witness may have advanced the same open span.
    pub(in crate::v2) fn settle_item(&mut self, start: u64, end: u64, passes: bool) {
        debug_assert_eq!(self.settled_position, start);
        debug_assert!(start <= end && end <= self.position);
        self.settled_position = end;
        if !passes {
            for span in &mut self.waiting {
                span.fail(start, end);
            }
            for (span, failed) in self.borrowed_waiting.iter().zip(&mut self.borrowed_failed) {
                Span::mark_failed(span.start, span.length, failed, start, end);
            }
            self.open.fail(start, end);
        }
    }

    /// A passing stage-two check with no retained evidence ends at a span
    /// reached by an oversized item.
    pub(in crate::v2) fn check(
        &self,
        table: &ParityTable<'_>,
    ) -> Option<(ParityMismatches, usize)> {
        if self.position - self.last_start > self.limit {
            return None;
        }
        let (data, failed) = if self.open.start == table.span.start {
            (&self.open.data, &self.open.failed)
        } else {
            self.waiting
                .iter()
                .map(|span| (span, &span.failed))
                .chain(self.borrowed_waiting.iter().zip(&self.borrowed_failed))
                .find_map(|(span, failed)| {
                    (span.start == table.span.start).then_some((&span.data, failed))
                })?
        };
        let mismatch = data.compare(table).ok()?;
        let unexplained = mismatch
            .data_shards()
            .filter(|&shard| failed[shard / MASK_WIDTH] & (1 << (shard % MASK_WIDTH)) == 0)
            .count();
        Some((mismatch, unexplained))
    }
    pub(in crate::v2) fn placement(&self, table: &ParityTable<'_>) -> bool {
        let end = table.span.end;
        end <= self.position
            && end > self.last_start
            && (table.geometry.span_bytes == SPAN_BYTES || end == self.position)
    }
}

/// Byte evidence for one logical span. Full-size shards can replace bytes
/// once the length rules rule out every shorter shard geometry.
#[derive(Debug)]
pub(super) enum SpanData<'a> {
    Prefix {
        earlier: &'a [u8],
        appended: Vec<u8>,
    },
    Shards(Box<Shards<'a>>),
}

impl SpanData<'_> {
    pub(super) const fn new() -> Self {
        Self::Prefix {
            earlier: &[],
            appended: Vec::new(),
        }
    }

    fn snapshot(&self) -> Result<SpanData<'_>, TryReserveError> {
        Ok(match self {
            Self::Prefix { earlier, appended } => {
                debug_assert_eq!(*earlier, []);
                SpanData::Prefix {
                    earlier: appended,
                    appended: Vec::new(),
                }
            }
            Self::Shards(shards) => {
                debug_assert_eq!(shards.earlier, &[] as &[ShardDigest]);
                SpanData::Shards(try_boxed(Shards {
                    earlier: &shards.digests,
                    digests: Vec::new(),
                    current: shards.current.clone(),
                    used: shards.used,
                })?)
            }
        })
    }

    fn owned_open(&self) -> Result<SpanData<'static>, TryReserveError> {
        Ok(match self {
            Self::Prefix { earlier, appended } => {
                debug_assert_eq!(*earlier, []);
                SpanData::Prefix {
                    earlier: &[],
                    appended: crate::v2::fields::copy_bytes(appended)?,
                }
            }
            Self::Shards(shards) => {
                debug_assert_eq!(shards.earlier, &[] as &[ShardDigest]);
                let mut digests = Vec::new();
                digests.try_reserve_exact(shards.digests.len())?;
                digests.extend_from_slice(&shards.digests);
                SpanData::Shards(try_boxed(Shards {
                    earlier: &[],
                    digests,
                    current: shards.current.clone(),
                    used: shards.used,
                })?)
            }
        })
    }

    pub(super) fn record(&mut self, bytes: &[u8]) -> Result<(), TryReserveError> {
        match self {
            Self::Prefix { earlier, appended }
                if earlier.len() + appended.len() + bytes.len() < HASHED_SPAN_THRESHOLD =>
            {
                appended.try_reserve(bytes.len())?;
                appended.extend_from_slice(bytes);
            }
            Self::Prefix { earlier, appended } => {
                let mut shards = Shards::new();
                shards.record(earlier)?;
                shards.record(appended)?;
                shards.record(bytes)?;
                *self = Self::Shards(try_boxed(shards)?);
            }
            Self::Shards(shards) => shards.record(bytes)?,
        }
        Ok(())
    }

    pub(super) fn compare(
        &self,
        table: &ParityTable<'_>,
    ) -> Result<ParityMismatches, ParitySpanLength> {
        match self {
            Self::Prefix { earlier, appended } => {
                let length = earlier.len() + appended.len();
                if length != table.geometry.span_bytes {
                    return Err(ParitySpanLength {
                        expected: table.geometry.span_bytes,
                        supplied: length,
                    });
                }
                Ok(table.compare_stream_shards([*earlier, appended.as_slice()].into_iter()))
            }
            Self::Shards(shards) => {
                let length =
                    (shards.earlier.len() + shards.digests.len()) * MAX_SHARD_BYTES + shards.used;
                if length != table.geometry.span_bytes {
                    return Err(ParitySpanLength {
                        expected: table.geometry.span_bytes,
                        supplied: length,
                    });
                }
                // The threshold establishes the table's shard width.
                debug_assert_eq!(table.geometry.shard_bytes, MAX_SHARD_BYTES);
                let mut data = [0; DATA_MASKS];
                for (index, (computed, expected)) in
                    shards.digests().zip(table.data_digests).enumerate()
                {
                    if computed != expected[1..] {
                        data[index / MASK_WIDTH] |= 1 << (index % MASK_WIDTH);
                    }
                }
                Ok(ParityMismatches {
                    data,
                    parity: table.compare_parity_shards(&shard_hasher()),
                })
            }
        }
    }
}

#[derive(Debug)]
pub(super) struct Shards<'a> {
    earlier: &'a [ShardDigest],
    digests: Vec<ShardDigest>,
    current: Hasher,
    used: usize,
}

impl Shards<'_> {
    fn new() -> Self {
        Self {
            earlier: &[],
            digests: Vec::new(),
            current: shard_hasher(),
            used: 0,
        }
    }

    fn record(&mut self, mut bytes: &[u8]) -> Result<(), TryReserveError> {
        let completed = (self.used + bytes.len()) / MAX_SHARD_BYTES;
        self.digests.try_reserve(completed)?;
        while !bytes.is_empty() {
            let length = (MAX_SHARD_BYTES - self.used).min(bytes.len());
            let (prefix, rest) = bytes.split_at(length);
            self.current.update(prefix);
            self.used += length;
            bytes = rest;
            if self.used == MAX_SHARD_BYTES {
                self.digests.push(digest(&self.current));
                self.current = shard_hasher();
                self.used = 0;
            }
        }
        Ok(())
    }

    pub(super) fn digests(&self) -> impl Iterator<Item = ShardDigest> + '_ {
        self.earlier
            .iter()
            .chain(&self.digests)
            .copied()
            .chain((self.used != 0).then(|| {
                let mut padded = self.current.clone();
                padded.update(&ZERO_PADDING[..MAX_SHARD_BYTES - self.used]);
                digest(&padded)
            }))
    }
}

fn digest(hasher: &Hasher) -> ShardDigest {
    let hash = hasher.finalize();
    core::array::from_fn(|index| hash.as_bytes()[index])
}

#[cfg(test)]
mod tests {
    use super::super::{DIGEST_ENTRY_BYTES, Geometry};
    use super::ParityTable;
    use super::{
        HASHED_SPAN_THRESHOLD, MAX_SHARD_BYTES, SpanData, ZERO_PADDING, digest, shard_hasher,
    };

    #[test]
    fn an_end_observation_can_attribute_damage_in_a_completed_span() {
        let length = super::SPAN_BYTES as u64;
        let geometry = Geometry::for_span(0, length).unwrap();
        let mut history = super::SpanHistory::new(length, 0);
        history.begin_item(0);
        for _ in 0..geometry.data_shards {
            history.advance(&ZERO_PADDING).unwrap();
        }
        let mut hash = shard_hasher();
        hash.update(&ZERO_PADDING);
        let zero = entry(digest(&hash));
        let mut data_digests = vec![zero; geometry.data_shards];
        data_digests[0][1] ^= 1;
        let parity_digests = vec![zero; geometry.parity_shards];
        let parity = vec![0; geometry.parity_shards * MAX_SHARD_BYTES];
        let table = ParityTable {
            span: 0..length,
            geometry,
            data_digests: &data_digests,
            parity_digests: &parity_digests,
            parity: &parity,
        };
        let mut observed = history.snapshot().unwrap();
        observed.finish_item(false);
        assert_eq!(observed.check(&table).unwrap().1, 0);
        assert_eq!(history.check(&table).unwrap().1, 1);
        observed.begin_item(length);
        assert!(!observed.placement(&table));
    }

    #[test]
    fn threshold_switch_keeps_the_padded_digest_of_every_shard() {
        let bytes: Vec<u8> = (0..HASHED_SPAN_THRESHOLD + 3 * MAX_SHARD_BYTES + 17)
            .map(|index| (index % 251) as u8)
            .collect();
        let mut span = SpanData::new();
        let before = HASHED_SPAN_THRESHOLD - 1;
        span.record(&bytes[..before]).unwrap();
        assert!(
            matches!(&span, SpanData::Prefix { earlier, appended } if earlier.is_empty() && appended == &bytes[..before])
        );
        for chunk in bytes[before..].chunks(137) {
            span.record(chunk).unwrap();
        }
        let SpanData::Shards(shards) = &span else {
            panic!("the threshold switches to fixed-size shard digests");
        };
        assert_eq!(
            shards.digests().collect::<Vec<_>>(),
            bytes
                .chunks(MAX_SHARD_BYTES)
                .map(|part| {
                    let mut hash = shard_hasher();
                    hash.update(part);
                    hash.update(&ZERO_PADDING[..MAX_SHARD_BYTES - part.len()]);
                    digest(&hash)
                })
                .collect::<Vec<_>>()
        );
        let geometry = Geometry::for_span(0, bytes.len() as u64).unwrap();
        let mut data_digests: Vec<_> = shards.digests().map(entry).collect();
        data_digests.last_mut().unwrap()[1] ^= 1;
        let parity = vec![0; geometry.parity_shards * MAX_SHARD_BYTES];
        let mut hash = shard_hasher();
        hash.update(&ZERO_PADDING);
        let parity_digests = vec![entry(digest(&hash)); geometry.parity_shards];
        let table = ParityTable {
            span: 0..bytes.len() as u64,
            geometry,
            data_digests: &data_digests,
            parity_digests: &parity_digests,
            parity: &parity,
        };
        let checked = span.compare(&table).unwrap();
        assert_eq!(checked, table.compare_shards(&bytes).unwrap());
        assert!(checked.data_shards().eq([data_digests.len() - 1]));

        for boundary in [HASHED_SPAN_THRESHOLD - 1, bytes.len() - 7] {
            let mut live = super::SpanHistory::new(bytes.len() as u64, 0);
            live.begin_item(0);
            live.advance(&bytes[..boundary]).unwrap();
            live.finish_item(true);
            let mut end = live.snapshot().unwrap();
            end.begin_item(boundary as u64);
            end.advance(&bytes[boundary..]).unwrap();
            end.finish_item(false);
            assert!(end.placement(&table));
            let (mismatches, unexplained) = end.check(&table).unwrap();
            assert_eq!(mismatches, checked);
            assert_eq!(unexplained, 0);
            assert_eq!(live.position(), boundary as u64);
        }

        let mut history = super::SpanHistory::new(bytes.len() as u64, 0);
        history.begin_item(0);
        history.advance(&bytes[..bytes.len() - 17]).unwrap();
        history.finish_item(true);
        history.begin_item(bytes.len() as u64 - 17);
        history.advance(&bytes[bytes.len() - 17..]).unwrap();
        history.finish_item(false);
        assert!(history.placement(&table));
        let (mismatch, unexplained) = history.check(&table).unwrap();
        assert_eq!(mismatch, checked);
        assert_eq!(unexplained, 0);

        let mut oversized = super::SpanHistory::new(bytes.len() as u64 - 1, 0);
        oversized.begin_item(0);
        oversized.advance(&bytes).unwrap();
        oversized.finish_item(true);
        assert!(oversized.placement(&table));
        assert!(oversized.check(&table).is_none());
    }

    fn entry(digest: [u8; 16]) -> [u8; DIGEST_ENTRY_BYTES] {
        let mut entry = [0x50; DIGEST_ENTRY_BYTES];
        entry[1..].copy_from_slice(&digest);
        entry
    }
}
