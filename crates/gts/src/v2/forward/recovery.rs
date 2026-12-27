// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::collections::{TryReserveError, VecDeque};

use purrdf_hash::blake3::RecordHasher;
use purrdf_lex::allocation::try_boxed;
use purrdf_lex::cbor::{
    BoundedStructuralFramer, DecodeErrorKind, StructuralAdvance, StructuralError,
};

use crate::v2::header::{RESYNC_PLACE_BYTES, ResyncMarker, forward_place, forward_tail};
use crate::v2::{PayloadBudget, RESYNC_MAX_BYTES};

const PREFIX_FIELDS: u8 = 5;

#[derive(Debug)]
pub(super) enum ScanError {
    Reserve(TryReserveError),
    Frame(StructuralError),
    Depth(StructuralError),
    Capacity { at: u64, count: u64 },
}

thin_rust_error::variant_from! { ScanError { Reserve(TryReserveError) } }

#[derive(Debug)]
pub(super) struct Recovered {
    pub(super) start: u64,
    pub(super) length: usize,
    pub(super) bytes: Vec<u8>,
    pub(super) past: RecordHasher,
}

#[derive(Debug)]
struct Candidate<P = RecordHasher> {
    start: u64,
    bytes: Vec<u8>,
    walked: usize,
    fields: u8,
    cursor: BoundedStructuralFramer,
    past: P,
    placed: Option<usize>,
}

#[derive(Clone, Copy, Debug)]
enum Decision {
    Waiting,
    Reject,
    Accept(usize),
}

impl<P> Candidate<P> {
    fn new(start: u64, bytes: &[u8], past: P) -> Result<Self, TryReserveError> {
        let mut kept = Vec::new();
        kept.try_reserve_exact(bytes.len())?;
        kept.extend_from_slice(bytes);
        let marker = ResyncMarker::BYTES.len();
        Ok(Self {
            start,
            bytes: kept,
            placed: None,
            walked: marker,
            fields: 0,
            cursor: BoundedStructuralFramer::new(start + marker as u64, RESYNC_PLACE_BYTES),
            past,
        })
    }

    fn observe(&mut self, budget: &mut PayloadBudget, depth: usize) -> Result<Decision, ScanError> {
        // The place check examines only the bounded prefix. Once it matches,
        // frame the entire candidate from its root, including the outer array.
        while self.fields < PREFIX_FIELDS {
            let end = self.bytes.len().min(RESYNC_PLACE_BYTES);
            if self.walked == end {
                return Ok(if end == RESYNC_PLACE_BYTES {
                    Decision::Reject
                } else {
                    Decision::Waiting
                });
            }
            match self.cursor.advance(&self.bytes[self.walked..end]) {
                Ok(StructuralAdvance::Complete(len)) => self.walked += len,
                Ok(_) => {
                    self.walked = end;
                    continue;
                }
                Err(error) if matches!(error.kind(), DecodeErrorKind::TooLong) => {
                    return Err(ScanError::Frame(error));
                }
                Err(_) => return Ok(Decision::Reject),
            }
            self.fields += 1;
            if self.fields == PREFIX_FIELDS {
                if !forward_place(&self.bytes[..self.walked], self.start) {
                    return Ok(Decision::Reject);
                }
                self.placed = Some(self.walked);
                self.cursor.reset_with_limit(self.start, depth);
                self.walked = 0;
                charge(budget, self.start)?;
            } else {
                self.cursor.reset(self.start + self.walked as u64);
            }
        }
        let end = self.bytes.len().min(RESYNC_MAX_BYTES);
        match self.cursor.advance(&self.bytes[self.walked..end]) {
            Ok(StructuralAdvance::Complete(len)) => {
                self.walked += len;
                Ok(if forward_tail(&self.bytes[..self.walked]) {
                    Decision::Accept(self.walked)
                } else {
                    Decision::Reject
                })
            }
            Ok(_) if end == RESYNC_MAX_BYTES => Ok(Decision::Reject),
            Ok(_) => {
                self.walked = end;
                Ok(Decision::Waiting)
            }
            Err(error) if matches!(error.kind(), DecodeErrorKind::Depth { .. }) => {
                Err(ScanError::Depth(error))
            }
            Err(error) if matches!(error.kind(), DecodeErrorKind::TooLong) => {
                Err(ScanError::Frame(error))
            }
            Err(_) => Ok(Decision::Reject),
        }
    }
}

/// A marker can occur in many provisional reads of the same retained
/// bytes. Keep the framing cursor only while more bytes can change its
/// verdict. Each read still has to reach the offset and pay its own charge.
#[derive(Debug)]
pub(super) struct Occurrence {
    pub(super) start: u64,
    check: std::sync::Mutex<Check>,
}

#[derive(Debug, Default)]
struct Check {
    placed: Option<usize>,
    state: CheckState,
}

#[derive(Debug, Default)]
enum CheckState {
    #[default]
    Unseen,
    Partial(Box<Candidate<()>>),
    Done {
        through: usize,
        result: Result<Decision, Box<StructuralError>>,
    },
}

impl Occurrence {
    pub(super) fn new(start: u64) -> Self {
        Self {
            start,
            check: std::sync::Mutex::default(),
        }
    }

    fn test(
        &self,
        (base, parts): (u64, [&[u8]; 3]),
        end: u64,
        depth: usize,
        budget: &mut PayloadBudget,
    ) -> Result<Decision, ScanError> {
        // No callbacks run while holding this lock. Only this cursor's
        // framing and wire checks can change its state.
        self.check
            .lock()
            .expect("private candidate check cannot unwind")
            .advance(self.start, (base, parts), end, depth, budget)
    }
}

impl Check {
    fn advance(
        &mut self,
        start: u64,
        (base, parts): (u64, [&[u8]; 3]),
        end: u64,
        depth: usize,
        budget: &mut PayloadBudget,
    ) -> Result<Decision, ScanError> {
        let Self { placed, state } = self;
        let available = (end - start).min(RESYNC_MAX_BYTES as u64) as usize;
        if let Some(length) = *placed {
            if available < length {
                return Ok(Decision::Waiting);
            }
            charge(budget, start)?;
        }
        if matches!(state, CheckState::Unseen) {
            *state =
                CheckState::Partial(try_boxed(Candidate::new(start, ResyncMarker::BYTES, ())?)?);
        }
        let candidate = match state {
            CheckState::Done { through, result } => {
                if available < *through {
                    return Ok(Decision::Waiting);
                }
                return result
                    .as_ref()
                    .copied()
                    .map_err(|cause| ScanError::Depth((**cause).clone()));
            }
            CheckState::Partial(candidate) => candidate,
            CheckState::Unseen => unreachable!("initialized above"),
        };
        let mut offset = base;
        for part in parts {
            let position = start + candidate.bytes.len() as u64;
            if position >= end {
                break;
            }
            let left = position.saturating_sub(offset).min(part.len() as u64) as usize;
            let right = end.saturating_sub(offset).min(part.len() as u64) as usize;
            offset += part.len() as u64;
            for &byte in &part[left..right] {
                candidate.bytes.try_reserve(1)?;
                candidate.bytes.push(byte);
                let through = candidate.bytes.len();
                let result = candidate.observe(budget, depth);
                *placed = candidate.placed;
                match result {
                    Ok(Decision::Waiting) => {}
                    Ok(decision) => {
                        *state = CheckState::Done {
                            through,
                            result: Ok(decision),
                        };
                        return Ok(decision);
                    }
                    Err(ScanError::Depth(cause)) => {
                        *state = CheckState::Done {
                            through,
                            result: Err(try_boxed(cause.clone())?),
                        };
                        return Err(ScanError::Depth(cause));
                    }
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(Decision::Waiting)
    }
}

fn charge(budget: &mut PayloadBudget, at: u64) -> Result<(), ScanError> {
    budget
        .charge_resync(RESYNC_MAX_BYTES as u64)
        .map_err(|count| ScanError::Capacity { at, count })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RunDecision {
    Waiting,
    Scan,
    ItemLimit,
}

/// Delimit the witness and the other held items before testing candidates
/// for a complete framing failure. The walk charges no payloads and needs
/// no retained body bytes, even when the witness extends past the scan range.
#[derive(Debug)]
pub(super) struct CompleteRun {
    failed_end: u64,
    scan_end: u64,
    position: u64,
    following_start: u64,
    remaining_items: u64,
    initial_items: u64,
    nesting_depth: usize,
    first: bool,
    witness_end: Option<u64>,
    cursor: Option<BoundedStructuralFramer>,
}

impl CompleteRun {
    pub(super) const fn new(failed_end: u64, remaining_items: u64, nesting_depth: usize) -> Self {
        Self {
            failed_end,
            scan_end: failed_end.saturating_add(RESYNC_MAX_BYTES as u64),
            position: failed_end,
            following_start: failed_end,
            remaining_items,
            initial_items: remaining_items,
            nesting_depth,
            first: true,
            witness_end: None,
            cursor: Some(BoundedStructuralFramer::new(failed_end, nesting_depth)),
        }
    }

    /// Project a later failure within this run using the boundaries and
    /// item count already established by the live walk.
    pub(super) fn at_held_loss(&self, end: u64) -> Self {
        let mut run = Self::new(end, self.remaining_items, self.nesting_depth);
        run.following_start = self.following_start;
        run.cursor = self
            .cursor
            .as_ref()
            .map(|_| BoundedStructuralFramer::new(end, self.nesting_depth));
        run
    }

    pub(super) const fn position(&self) -> u64 {
        self.position
    }

    const fn counted(&self) -> u64 {
        self.initial_items - self.remaining_items
    }

    /// The end of the item that follows the witness, when this run reached
    /// its scan decision and walked that item whole. `held` holds the bytes
    /// from `held_start` through this run's position.
    pub(super) fn following_item_end(&self, held_start: u64, held: &[u8]) -> Option<u64> {
        let start = self.witness_end?;
        if self.decision(false) != RunDecision::Scan || self.counted() < 2 {
            return None;
        }
        let bytes = held.get(usize::try_from(start.checked_sub(held_start)?).ok()?..)?;
        let mut cursor = BoundedStructuralFramer::new(start, self.nesting_depth);
        match cursor.advance(bytes) {
            Ok(StructuralAdvance::Complete(_)) if cursor.offset() <= self.position => {
                Some(cursor.offset())
            }
            _ => None,
        }
    }

    /// The run of the failed witness that follows this run's failed item,
    /// taken over from this run's walk.
    ///
    /// `next` has just held its own witness, which ends at `witness_end`, the
    /// end of the item after this run's witness. This run walked the same
    /// bytes from that boundary with the same framing and counted the same
    /// items, so `next` continues from this run's position without walking
    /// them again. The result is `None` unless `next` is in exactly that
    /// state and the walked items leave its item limit unreached, which
    /// keeps every decision where a fresh walk would make it.
    pub(super) fn continued(self, next: &Self, witness_end: u64) -> Option<Self> {
        let fresh = next.counted() == 1
            && !next.first
            && next.cursor.is_some()
            && next.position == witness_end
            && next.following_start == witness_end
            && Some(next.failed_end) == self.witness_end;
        if !fresh || self.position < witness_end || self.position >= next.scan_end {
            return None;
        }
        let remaining_items = next
            .remaining_items
            .checked_sub(self.counted().checked_sub(2)?)
            .filter(|&remaining| remaining != 0)?;
        Some(Self {
            failed_end: next.failed_end,
            scan_end: next.scan_end,
            position: self.position,
            following_start: self.following_start,
            remaining_items,
            initial_items: next.initial_items,
            nesting_depth: next.nesting_depth,
            first: false,
            witness_end: next.witness_end,
            cursor: self.cursor,
        })
    }

    /// An observed end, including a failed read, does not count a partial item.
    pub(super) const fn decision(&self, end: bool) -> RunDecision {
        if self.remaining_items == 0 {
            RunDecision::ItemLimit
        } else if end || (!self.first && self.position >= self.scan_end) {
            RunDecision::Scan
        } else {
            RunDecision::Waiting
        }
    }

    pub(super) const fn remaining_items(&self) -> u64 {
        self.remaining_items
    }

    pub(super) const fn needs_witness(&self) -> bool {
        self.first
    }

    pub(super) const fn last_complete_boundary(&self) -> u64 {
        self.following_start
    }

    pub(super) const fn region_start(&self) -> Option<u64> {
        if self.cursor.is_none() {
            Some(self.following_start)
        } else {
            None
        }
    }

    /// Supply the witness boundary that established the failed link. An
    /// undelimitable witness counts once and the rest of its region is held.
    pub(super) fn hold_witness(&mut self, end: u64, delimitable: bool) {
        debug_assert!(self.first && self.position == self.failed_end && end > self.position);
        self.position = end;
        self.cursor = delimitable.then(|| BoundedStructuralFramer::new(end, self.nesting_depth));
        if delimitable {
            self.following_start = end;
            self.witness_end = Some(end);
        }
        self.first = false;
        self.remaining_items -= 1;
    }

    /// Consume only through this run's decision point. A following region
    /// that loses framing counts once and satisfies the witness boundary.
    ///
    /// The count is returned with the outcome. On a stop, it covers the
    /// complete items consumed before the stop and no byte of the failing
    /// item, so the caller retains exactly the bytes the run has moved past.
    pub(super) fn advance(&mut self, bytes: &[u8]) -> (usize, Result<(), StructuralError>) {
        self.advance_until(bytes, false)
    }

    /// A live stream must apply P7 work at every complete item, even
    /// when a single input buffer crosses several item boundaries.
    pub(super) fn advance_boundary(
        &mut self,
        bytes: &[u8],
    ) -> (usize, Result<(), StructuralError>) {
        self.advance_until(bytes, true)
    }

    fn advance_until(
        &mut self,
        bytes: &[u8],
        single: bool,
    ) -> (usize, Result<(), StructuralError>) {
        let mut taken = 0;
        let mut completed = 0;
        while taken < bytes.len() && self.decision(false) == RunDecision::Waiting {
            let available = &bytes[taken..];
            let input = if self.first {
                available
            } else {
                &available[..(self.scan_end - self.position).min(available.len() as u64) as usize]
            };
            let Some(cursor) = &mut self.cursor else {
                taken += input.len();
                self.position += input.len() as u64;
                continue;
            };
            match cursor.advance(input) {
                Ok(StructuralAdvance::Complete(_)) => {
                    taken += (cursor.offset() - self.position) as usize;
                    self.position = cursor.offset();
                    self.following_start = self.position;
                    completed = taken;
                    cursor.reset(self.position);
                }
                Ok(_) => {
                    taken += input.len();
                    self.position = cursor.offset();
                    continue;
                }
                Err(error) if matches!(error.kind(), DecodeErrorKind::Malformed(_)) => {
                    taken += (cursor.offset() - self.position) as usize;
                    self.position = cursor.offset();
                    self.cursor = None;
                }
                Err(error) => return (completed, Err(error)),
            }
            self.first = false;
            self.remaining_items -= 1;
            if single && completed != 0 {
                break;
            }
        }
        (taken, Ok(()))
    }

    /// Evaluate only the complete markers in a retained range. Candidate
    /// checks, prefix limits and charges are the live scanner's. Stop at
    /// the first incomplete candidate, which can still precede a later one.
    pub(super) fn scan_indexed(
        &self,
        (start, parts, mut past): (u64, [&[u8]; 3], RecordHasher),
        starts: &VecDeque<Occurrence>,
        budget: &mut PayloadBudget,
        received: u64,
    ) -> Result<(u64, Option<Recovered>), ScanError> {
        if self.decision(true) != RunDecision::Scan || budget.total_refused() {
            return Ok((start, None));
        }
        let end = self.scan_end.min(received);
        let first = starts.partition_point(|entry| entry.start < start);
        for entry in starts.range(first..) {
            let at = entry.start;
            if at >= self.failed_end || end.saturating_sub(at) < ResyncMarker::BYTES.len() as u64 {
                break;
            }
            let length = match entry.test((start, parts), end, self.nesting_depth, budget)? {
                Decision::Waiting => break,
                Decision::Reject => continue,
                Decision::Accept(length) => length,
            };
            // Only a winning candidate needs the preceding byte digest.
            let mut bytes = Vec::new();
            bytes.try_reserve_exact(length)?;
            let finish = at + length as u64;
            let mut base = start;
            for part in parts {
                let left = at.saturating_sub(base).min(part.len() as u64) as usize;
                let right = finish.saturating_sub(base).min(part.len() as u64) as usize;
                past.update(&part[..left]);
                bytes.extend_from_slice(&part[left..right]);
                base += part.len() as u64;
            }
            return Ok((
                finish,
                Some(Recovered {
                    start: at,
                    length,
                    bytes,
                    past,
                }),
            ));
        }
        Ok((self.failed_end, None))
    }

    /// Test only starts before the failed item's end, with at most the
    /// fixed lookahead beyond it. The caller supplies an eligible retained
    /// range and keeps the suffix available for replay after acceptance.
    pub(super) fn scan<'a>(
        &self,
        start: u64,
        parts: impl IntoIterator<Item = &'a [u8]> + Clone,
        past: RecordHasher,
        budget: &mut PayloadBudget,
        observed_end: Option<u64>,
    ) -> Result<(u64, Option<Recovered>), ScanError> {
        if self.decision(observed_end.is_some()) != RunDecision::Scan || budget.total_refused() {
            return Ok((start, None));
        }
        let end = self.scan_end.min(observed_end.unwrap_or(self.position));
        let needed = end.saturating_sub(start);
        let available = parts.clone().into_iter().fold(0u64, |length, bytes| {
            length.saturating_add(bytes.len() as u64)
        });
        if available < needed {
            return Ok((start, None));
        }
        let mut at = start;
        let mut scanner = Scanner::new(start, past, self.nesting_depth);
        for bytes in parts {
            if at >= end {
                break;
            }
            let length = (end - at).min(bytes.len() as u64) as usize;
            let (taken, recovered) =
                scanner.advance_before(&bytes[..length], budget, self.failed_end)?;
            at += taken as u64;
            if recovered.is_some() || scanner.settled_before(self.failed_end) {
                return Ok((at, recovered));
            }
        }
        Ok((at, None))
    }
}

/// Search an eligible run in source order. Buffered alternatives are all
/// inside the earliest unresolved candidate's maximum encoded length.
#[derive(Debug)]
pub(super) struct Scanner {
    position: u64,
    nesting_depth: usize,
    marker: ResyncMarker,
    candidate: Option<Candidate>,
    alternatives: VecDeque<u64>,
    past: RecordHasher,
}

impl Scanner {
    pub(super) fn new(position: u64, past: RecordHasher, nesting_depth: usize) -> Self {
        Self {
            position,
            nesting_depth,
            marker: ResyncMarker::default(),
            candidate: None,
            alternatives: VecDeque::new(),
            past,
        }
    }

    pub(super) fn advance(
        &mut self,
        bytes: &[u8],
        budget: &mut PayloadBudget,
    ) -> Result<(usize, Option<Recovered>), ScanError> {
        self.advance_before(bytes, budget, u64::MAX)
    }

    fn advance_before(
        &mut self,
        bytes: &[u8],
        budget: &mut PayloadBudget,
        starts_before: u64,
    ) -> Result<(usize, Option<Recovered>), ScanError> {
        let mut hashed = 0;
        for (index, &byte) in bytes.iter().enumerate() {
            self.position += 1;
            if let Some(candidate) = self.candidate.as_mut() {
                candidate.bytes.try_reserve(1)?;
                candidate.bytes.push(byte);
            }
            // A candidate may need more bytes after the final eligible
            // marker start. Only finish prefixes that began in the run.
            if self.position - self.marker.prefix_len() as u64 <= starts_before {
                let previous = self.marker.prefix_len();
                let hit = self.marker.advance(byte);
                let matched = self.marker.prefix_len();
                if hit {
                    let start = self.position - ResyncMarker::BYTES.len() as u64;
                    if self.candidate.is_none() {
                        self.candidate = Some(Candidate::new(
                            start,
                            ResyncMarker::BYTES,
                            self.past.clone(),
                        )?);
                    } else {
                        self.alternatives.try_reserve(1)?;
                        self.alternatives.push_back(start);
                    }
                    self.past.update(ResyncMarker::BYTES);
                    hashed = index + 1;
                } else if matched == 1 || (previous != 0 && matched == 0) {
                    // A possible marker stays outside the digest until the
                    // next byte decides whether its start is a candidate.
                    if previous == 0 {
                        self.past.update(&bytes[hashed..index]);
                    } else {
                        self.past.update(&ResyncMarker::BYTES[..previous]);
                        if matched == 0 {
                            self.past.update(&[byte]);
                        }
                    }
                    hashed = index + 1;
                }
            }
            if let Some(recovered) = self.current(budget)? {
                return Ok((index + 1, Some(recovered)));
            }
            if self.settled_before(starts_before) {
                return Ok((index + 1, None));
            }
        }
        if self.marker.prefix_len() == 0 {
            self.past.update(&bytes[hashed..]);
        }
        Ok((bytes.len(), None))
    }

    /// Whether every marker that starts before `starts_before` has been seen
    /// and decided, so the rest of the range can hold no candidate.
    const fn settled_before(&self, starts_before: u64) -> bool {
        self.candidate.is_none() && self.position - self.marker.prefix_len() as u64 >= starts_before
    }

    fn current(&mut self, budget: &mut PayloadBudget) -> Result<Option<Recovered>, ScanError> {
        while let Some(mut candidate) = self.candidate.take() {
            match candidate.observe(budget, self.nesting_depth)? {
                Decision::Waiting => {
                    self.candidate = Some(candidate);
                    return Ok(None);
                }
                Decision::Accept(length) => {
                    self.alternatives.clear();
                    return Ok(Some(Recovered {
                        start: candidate.start,
                        length,
                        bytes: candidate.bytes,
                        past: candidate.past,
                    }));
                }
                Decision::Reject => {
                    if let Some(next) = self.alternatives.pop_front() {
                        let skip = (next - candidate.start) as usize;
                        let mut past = candidate.past;
                        past.update(&candidate.bytes[..skip]);
                        self.candidate =
                            Some(Candidate::new(next, &candidate.bytes[skip..], past)?);
                    }
                }
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use crate::v2::rdf::{UNIT_CONTEXT, unit_digest};
    use crate::v2::{Item, PayloadCapacity, ReadCapacity};

    use super::*;

    #[test]
    fn complete_failure_tests_candidates_after_held_items_are_counted() {
        let bytes =
            include_bytes!("../../../tests/fixtures/v2/P1/resync-order-held-after-g.whole.bin");
        let failed = 114;
        let failed_end = failed
            + Item::first(&bytes[failed..])
                .unwrap()
                .unwrap()
                .bytes()
                .len();
        let past = RecordHasher::new_derive_key(UNIT_CONTEXT);
        let mut hash = past;
        hash.update(&bytes[..failed]);
        for width in [1, 21, bytes.len()] {
            let mut run = CompleteRun::new(failed_end as u64, 3, crate::v2::NESTING_LIMIT);
            let mut budget = PayloadBudget::new(PayloadCapacity {
                decoded_bytes_per_read: 4114,
                ..ReadCapacity::default().payload
            });
            budget.charge_resync(18).unwrap();
            for part in bytes[failed_end..].chunks(width) {
                let (taken, outcome) = run.advance(part);
                outcome.unwrap();
                assert_eq!(taken, part.len());
            }
            assert_eq!(run.decision(false), RunDecision::Waiting);
            assert!(
                run.scan(
                    failed as u64,
                    bytes[failed..].chunks(width),
                    hash.clone(),
                    &mut budget,
                    None,
                )
                .unwrap()
                .1
                .is_none()
            );
            assert_eq!(budget.charged(), 18);
            assert_eq!(run.decision(true), RunDecision::Scan);
            let incomplete = &bytes[failed..bytes.len() - 1];
            assert!(
                run.scan(
                    failed as u64,
                    [incomplete],
                    hash.clone(),
                    &mut budget,
                    Some(bytes.len() as u64)
                )
                .unwrap()
                .1
                .is_none()
            );
            assert_eq!(budget.charged(), 18);
            let (_, hit) = run
                .scan(
                    failed as u64,
                    bytes[failed..].chunks(width),
                    hash.clone(),
                    &mut budget,
                    Some(bytes.len() as u64),
                )
                .unwrap();
            let hit = hit.expect("the failed frame holds a valid candidate");
            assert_eq!(hit.start, 370);
            assert_eq!(hit.past.finalize().as_bytes(), &unit_digest(&bytes[..370]));
            assert_eq!(budget.charged(), 4114);
            assert_eq!(run.decision(false), RunDecision::Waiting);
        }
        let mut stopped = CompleteRun::new(failed_end as u64, 1, crate::v2::NESTING_LIMIT);
        let witness = Item::first(&bytes[failed_end..]).unwrap().unwrap();
        let (taken, outcome) = stopped.advance(&bytes[failed_end..]);
        outcome.unwrap();
        assert_eq!(taken, witness.bytes().len());
        assert_eq!(stopped.decision(false), RunDecision::ItemLimit);
        assert_eq!(stopped.remaining_items(), 0);
        let mut budget = PayloadBudget::new(ReadCapacity::default().payload);
        assert!(
            stopped
                .scan(
                    failed as u64,
                    [&bytes[failed..]],
                    hash,
                    &mut budget,
                    Some(bytes.len() as u64)
                )
                .unwrap()
                .1
                .is_none()
        );
        assert_eq!(budget.charged(), 0);
    }

    #[test]
    fn a_depth_stop_reports_the_complete_items_before_it() {
        // One complete item, then an item nested past the limit in the same
        // call: the complete item is consumed, the nested item is not.
        let mut bytes = vec![0x00];
        bytes.extend(std::iter::repeat_n(0x81, crate::v2::NESTING_LIMIT + 1));
        bytes.push(0x00);
        let mut run = CompleteRun::new(2, u64::MAX, crate::v2::NESTING_LIMIT);
        let (consumed, outcome) = run.advance(&bytes);
        assert_eq!(consumed, 1);
        assert!(matches!(
            outcome.unwrap_err().kind(),
            DecodeErrorKind::Depth { .. }
        ));
        assert_eq!(run.last_complete_boundary(), 3);
    }

    #[test]
    fn decision_waits_for_a_long_witness_but_bounds_candidate_starts() {
        let mut witness = vec![0x59, 0x20, 0x00];
        witness.resize(8195, 0);
        witness.push(0);
        let mut run = CompleteRun::new(44, 4, crate::v2::NESTING_LIMIT);
        let (taken, outcome) = run.advance(&witness[..4096]);
        outcome.unwrap();
        assert_eq!(taken, 4096);
        assert_eq!(run.decision(false), RunDecision::Waiting);
        let (taken, outcome) = run.advance(&witness[4096..]);
        outcome.unwrap();
        assert_eq!(taken, 4099);
        assert_eq!(run.decision(false), RunDecision::Scan);
        assert_eq!(run.remaining_items(), 3);

        let mut short = CompleteRun::new(44, 4, crate::v2::NESTING_LIMIT);
        let lead = [0];
        let (taken, outcome) = short.advance(&lead);
        outcome.unwrap();
        assert_eq!(taken, 1);
        assert_eq!(short.decision(false), RunDecision::Waiting);
        let (taken, outcome) = short.advance(&witness);
        outcome.unwrap();
        assert_eq!(taken, 4095);
        assert_eq!(short.decision(false), RunDecision::Scan);
        assert_eq!(short.remaining_items(), 3);

        let bytes =
            include_bytes!("../../../tests/fixtures/v2/P1/resync-first-byte-foreign.whole.bin");
        let mut budget = PayloadBudget::new(ReadCapacity::default().payload);
        // The same marker at offset two is admitted only if its start is
        // inside the failed run, even when its body extends into lookahead.
        for (failed_end, expected) in [(2, None), (3, Some(2))] {
            let mut run = CompleteRun::new(failed_end, u64::MAX, crate::v2::NESTING_LIMIT);
            run.advance(&bytes[failed_end as usize..]).1.unwrap();
            let (_, found) = run
                .scan(
                    0,
                    [&bytes[..]],
                    RecordHasher::new_derive_key(UNIT_CONTEXT),
                    &mut budget,
                    Some(bytes.len() as u64),
                )
                .unwrap();
            assert_eq!(found.map(|hit| hit.start), expected);
        }
        assert_eq!(budget.charged(), RESYNC_MAX_BYTES as u64);
    }

    #[test]
    fn scan_resumes_across_parts_and_admits_the_candidate_before_the_tail() {
        let bytes =
            include_bytes!("../../../tests/fixtures/v2/P1/resync-first-byte-foreign.whole.bin");
        let start = 2;
        let opener = Item::first(&bytes[start..]).unwrap().unwrap();
        let end = start + opener.bytes().len();
        for width in [1, 17, end] {
            let mut budget = PayloadBudget::new(ReadCapacity::default().payload);
            let mut scan = Scanner::new(
                0,
                RecordHasher::new_derive_key(UNIT_CONTEXT),
                crate::v2::NESTING_LIMIT,
            );
            let mut hit = None;
            for part in bytes[..end].chunks(width) {
                let (consumed, found) = scan.advance(part, &mut budget).unwrap();
                assert_eq!(consumed, part.len());
                if found.is_some() {
                    assert!(hit.is_none());
                    hit = found;
                }
            }
            let recovered = hit.unwrap();
            assert_eq!(recovered.start, start as u64);
            assert_eq!(recovered.length, end - start);
            assert_eq!(recovered.bytes, bytes[start..end]);
            assert_eq!(
                recovered.past.finalize().as_bytes(),
                &unit_digest(&bytes[..start])
            );
            assert_eq!(budget.charged(), RESYNC_MAX_BYTES as u64);
        }

        let mut capped = PayloadBudget::new(PayloadCapacity {
            decoded_bytes_per_read: RESYNC_MAX_BYTES as u64 - 1,
            ..ReadCapacity::default().payload
        });
        let error = Scanner::new(
            0,
            RecordHasher::new_derive_key(UNIT_CONTEXT),
            crate::v2::NESTING_LIMIT,
        )
        .advance(&bytes[..end - 1], &mut capped)
        .unwrap_err();
        match error {
            ScanError::Capacity { at, count } => {
                assert_eq!((at, count), (start as u64, RESYNC_MAX_BYTES as u64));
            }
            ScanError::Reserve(cause) => panic!("unexpected resource refusal: {cause}"),
            ScanError::Frame(cause) | ScanError::Depth(cause) => {
                panic!("unexpected framing resource refusal: {cause}")
            }
        }
    }
}
