// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use core::{cmp::Ordering, fmt, ops::Range};

use purrdf_hash::blake3::Hasher;
use purrdf_lex::cbor::{DecodeErrorKind, StructuralError, head};

use super::{
    HEADER_CONTEXT, Header, ResyncDeclaration, read_digest, read_lineage, read_profile,
    read_registry_hash,
};
use crate::v2::fields::{Fields, wire_head_width};
use crate::v2::{
    BLAKE3_256, GENERATION, Item, MalformedReason, PayloadBudget, RESYNC_KIND, RESYNC_MAX_BYTES,
    WireError,
};

const MAX_MARKS: u64 = 64;
const BYTE_LIMIT: WireError = WireError::new(MalformedReason::OutOfRange, RESYNC_MAX_BYTES);
const PATTERN: &[u8; 20] = &[
    0x8b, 0x05, 0x02, 0x50, 0xfc, 0xf3, 0xeb, 0x32, 0xa2, 0xf0, 0x26, 0x7d, 0xd1, 0x6a, 0x53, 0xf0,
    0x9b, 0xff, 0x87, 0x92,
];

#[derive(Clone, Copy, Debug, Default)]
pub(in crate::v2) struct ResyncMarker {
    matched: usize,
}

#[cfg(test)]
std::thread_local! {
    static MARKER_STEPS: std::cell::Cell<(usize, usize, usize)> = const { std::cell::Cell::new((0, 0, 0)) };
}

impl ResyncMarker {
    #[cfg(test)]
    pub(in crate::v2) fn steps() -> (usize, usize, usize) {
        MARKER_STEPS.get()
    }

    pub(in crate::v2) const BYTES: &'static [u8; 20] = PATTERN;

    pub(in crate::v2) const fn prefix_len(self) -> usize {
        self.matched
    }

    pub(in crate::v2) fn advance(&mut self, byte: u8) -> bool {
        #[cfg(test)]
        MARKER_STEPS
            .with(|counts| counts.update(|(steps, places, tails)| (steps + 1, places, tails)));
        if byte != PATTERN[self.matched] {
            // The initial byte does not occur within the pattern.
            debug_assert!(!PATTERN[1..].contains(&PATTERN[0]));
            self.matched = usize::from(byte == PATTERN[0]);
            return false;
        }
        self.matched += 1;
        if self.matched == PATTERN.len() {
            self.matched = 0;
            return true;
        }
        false
    }
}

pub(in crate::v2) fn forward_place(bytes: &[u8], at: u64) -> bool {
    #[cfg(test)]
    MARKER_STEPS.with(|counts| counts.update(|(steps, places, tails)| (steps, places + 1, tails)));
    ResyncPrefix::read(bytes, true).is_ok_and(|prefix| prefix.place == at)
}

/// Maximum prefix size through the declared offset (P1 §6.7).
pub(in crate::v2) const RESYNC_PLACE_BYTES: usize = 104;

pub(in crate::v2) fn forward_tail(bytes: &[u8]) -> bool {
    #[cfg(test)]
    MARKER_STEPS.with(|counts| counts.update(|(steps, places, tails)| (steps, places, tails + 1)));
    ResyncPrefix::read(bytes, true)
        .and_then(|prefix| prefix.read_tail(bytes, &mut None))
        .is_ok_and(|(header, stored, length)| {
            length == bytes.len()
                && header
                    .identifier
                    .as_ref()
                    .is_some_and(|id| id.as_slice() == stored)
        })
}

/// A resync opener whose place, fields and identifier passed the candidate test.
#[derive(Debug)]
#[non_exhaustive]
pub struct ResyncCandidate<'a> {
    /// Start of the opener in the original file.
    pub offset: usize,
    /// Exact serialized opener, ending at the next item boundary.
    pub bytes: &'a [u8],
    /// Parsed opener, including the verified segment identifier.
    pub header: Header<'a>,
}

/// Passive diagnostic evidence carried by a resync opener.
///
/// The ranges are relative to the file as read, after adjusting for the
/// opener's actual position. These marks do not attest to their targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ResyncDiagnostic {
    /// A finding testified to by the writer, not a reader finding.
    ObservedDefect {
        /// First byte in the writer's observed range, as placed in this file.
        offset: u64,
        /// Number of bytes in the range.
        length: u64,
        /// Finding code in the GTS registry.
        finding: u64,
        /// Optional reason code in the GTS registry.
        reason: Option<u64>,
        /// Number of observations the writer reports.
        count: u64,
    },
    /// Bytes the writer identifies as filler.
    Filler {
        /// First byte of filler as placed in this file.
        offset: u64,
        /// Number of bytes reported as filler.
        length: u64,
    },
}

impl ResyncDiagnostic {
    fn relocate(&mut self, displacement: u64) {
        // Applicability has already proved offset + length <= the declared
        // placement. Adding the difference cannot exceed actual placement.
        let (Self::ObservedDefect { offset, .. } | Self::Filler { offset, .. }) = self;
        *offset += displacement;
    }
}

/// Visit applicable observed-defect and filler marks on a framed resync item.
///
/// A displaced opener moves byte targets forward by the same displacement.
/// If the actual offset precedes the declared position, no mark is applied.
/// This inspection does not evaluate the writer's claims or affect recovery.
///
/// # Errors
/// Returns an opener wire error before calling the visitor if the item is
/// not a well-formed resync opener. Inapplicable marks are skipped.
pub fn inspect_resync_diagnostics(
    item: Item<'_>,
    actual_offset: u64,
    mut visit: impl FnMut(ResyncDiagnostic),
) -> Result<(), WireError> {
    Header::decode_resync(item)?;
    inspect_marks(item.bytes(), actual_offset, |mark, displacement| {
        if let ApplicableMark::Diagnostic(mut mark) = mark {
            mark.relocate(displacement);
            visit(mark);
        }
        Ok(())
    })
}

pub(in crate::v2) fn inspect_marks<E: From<WireError>>(
    bytes: &[u8],
    actual_offset: u64,
    mut visit: impl FnMut(ApplicableMark, u64) -> Result<(), E>,
) -> Result<(), E> {
    let mut prefix = ResyncPrefix::read(bytes, false)?;
    let displacement = actual_offset.checked_sub(prefix.place);
    prefix.read_past()?;
    for _ in 0..prefix.fields.array()? {
        let remaining = prefix.fields.remaining();
        let start = prefix.fields.offset();
        prefix.fields.closed_value()?;
        let mark = &remaining[..prefix.fields.offset() - start];
        if let Some(mark) = applicable_mark(mark, prefix.place) {
            // Only byte targets require a placeable range.
            if let Some(delta) = displacement {
                visit(mark, delta)?;
            } else if matches!(mark, ApplicableMark::Hostile(MarkTarget::Scope)) {
                visit(mark, 0)?;
            }
        }
    }
    Ok(())
}

/// The first resync candidate refused by the total decoded-byte budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ResyncRefusal {
    /// Start of the occurrence whose charge was refused.
    pub offset: usize,
    /// Total decoded bytes including the attempted charge, saturated at the wire limit.
    pub requested_total: u64,
}

impl fmt::Display for ResyncRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "GTS resync at byte {} would charge {} total decoded bytes",
            self.offset, self.requested_total
        )
    }
}

impl std::error::Error for ResyncRefusal {}

impl purrdf_hash::error::StructuredError for ResyncRefusal {
    fn visit<'error>(&'error self, visitor: &mut dyn purrdf_hash::error::ErrorVisitor<'error>) {
        use purrdf_hash::error::ErrorValue;
        visitor.variant("gts-v2-resync-total-decoded");
        visitor.value(Some("offset"), ErrorValue::ByteCount(self.offset as u128));
        visitor.value(
            Some("count"),
            ErrorValue::ByteCount(u128::from(self.requested_total)),
        );
    }
}

/// Test resync candidates in the runs selected by a GTS v2 framing walk.
///
/// Supply one scanner for a read. Runs arrive in file order and may overlap.
/// The framing walk decides when a run is eligible, including item capacity
/// and the exclusion of the preceding item when it was healed.
pub struct ResyncScan<'a> {
    bytes: &'a [u8],
    next: usize,
    max_depth: usize,
    depth_refusal: Option<(usize, usize, StructuralError)>,
}

impl fmt::Debug for ResyncScan<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResyncScan")
            .field("file_len", &self.bytes.len())
            .field("next", &self.next)
            .field("max_depth", &self.max_depth)
            .finish()
    }
}

impl<'a> ResyncScan<'a> {
    /// Start scanning runs in the original file.
    #[must_use]
    pub const fn new(bytes: &'a [u8]) -> Self {
        Self::with_depth(bytes, crate::v2::NESTING_LIMIT)
    }

    /// Start scanning runs under a caller-owned structural depth ceiling.
    pub(in crate::v2) const fn with_depth(bytes: &'a [u8], max_depth: usize) -> Self {
        Self {
            bytes,
            next: 0,
            max_depth: if max_depth < crate::v2::NESTING_LIMIT {
                max_depth
            } else {
                crate::v2::NESTING_LIMIT
            },
            depth_refusal: None,
        }
    }
    /// First prefix byte not yet examined by this scanner.
    pub(in crate::v2) const fn next_offset(&self) -> usize {
        self.next
    }

    pub(in crate::v2) fn restore_offset(&mut self, offset: usize) {
        self.next = offset;
    }

    /// Take the first candidate framing refusal caused by the depth ceiling.
    pub(in crate::v2) fn take_depth_refusal(&mut self) -> Option<(usize, usize, StructuralError)> {
        self.depth_refusal.take()
    }

    /// Find the first acceptable occurrence starting in the supplied run.
    ///
    /// A candidate may extend past the run's end. An overlapping later run
    /// skips offsets already examined. All candidates use the read's shared
    /// payload budget, including those rejected after their place is checked.
    ///
    /// # Errors
    /// Returns the offset and attempted total on the first decoded-byte
    /// refusal. An exhausted total prevents further candidate tests.
    pub fn scan(
        &mut self,
        run: Range<usize>,
        budget: &mut PayloadBudget,
    ) -> Result<Option<ResyncCandidate<'a>>, ResyncRefusal> {
        let start = run.start.max(self.next);
        let end = run.end.min(self.bytes.len());
        if start >= end || budget.total_refused() {
            return Ok(None);
        }
        let lookahead = (end.saturating_add(PATTERN.len() - 1)).min(self.bytes.len());
        for (relative, window) in self.bytes[start..lookahead]
            .windows(PATTERN.len())
            .enumerate()
        {
            if window != PATTERN {
                continue;
            }
            let offset = start + relative;
            self.next = offset + 1;
            let bytes = &self.bytes[offset
                ..offset
                    .saturating_add(RESYNC_MAX_BYTES)
                    .min(self.bytes.len())];
            let place_bytes = &bytes[..bytes.len().min(RESYNC_PLACE_BYTES)];
            let Ok(mut prefix) = ResyncPrefix::read(place_bytes, true) else {
                continue;
            };
            if prefix.place != offset as u64 {
                continue;
            }
            budget
                .charge_resync(RESYNC_MAX_BYTES as u64)
                .map_err(|requested_total| ResyncRefusal {
                    offset,
                    requested_total,
                })?;
            let item = match Item::first_with_depth(bytes, self.max_depth) {
                Ok(Some(item)) => item,
                Err(error) if matches!(error.kind(), DecodeErrorKind::Depth { .. }) => {
                    self.depth_refusal = Some((offset, self.max_depth, error));
                    self.next = self.bytes.len();
                    return Ok(None);
                }
                Ok(None) | Err(_) => continue,
            };
            let bytes = item.bytes();
            let tail_start = prefix.fields.offset();
            let Some(tail) = bytes.get(tail_start..) else {
                continue;
            };
            prefix.fields = Fields::at(tail, tail_start);
            if let Ok((header, stored, len)) = prefix.read_tail(bytes, &mut None)
                && header.identifier.as_ref().is_some_and(|id| stored == id)
            {
                return Ok(Some(ResyncCandidate {
                    offset,
                    bytes: &bytes[..len],
                    header,
                }));
            }
        }
        self.next = end;
        Ok(None)
    }
}

impl<'a> Header<'a> {
    pub(in crate::v2) fn decode_resync(item: Item<'a>) -> Result<Self, WireError> {
        Self::decode_resync_with_stored(item).map(|(header, _)| header)
    }

    pub(in crate::v2) fn decode_resync_with_stored(
        item: Item<'a>,
    ) -> Result<(Self, &'a [u8]), WireError> {
        let bytes = item.bytes();
        if bytes.len() > RESYNC_MAX_BYTES {
            let (prefix, tail) = bytes.split_at(RESYNC_MAX_BYTES);
            let mut oversized = OversizedResync::new(prefix);
            oversized.receive(prefix, tail);
            return Err(oversized.finding());
        }
        ResyncPrefix::read(bytes, false)
            .and_then(|prefix| prefix.read_tail(bytes, &mut None))
            .map(|(header, stored, _)| (header, stored))
    }
}

/// The result of walking a resync opener that has crossed the byte cap.
#[derive(Debug)]
pub(in crate::v2) struct OversizedResync {
    finding: WireError,
    comparison: Option<MarkComparison>,
}

#[derive(Debug)]
struct MarkComparison {
    offset: usize,
    order: MarkOrder,
    pending_shape: Option<MarkHead>,
}

#[derive(Debug)]
enum MarkOrder {
    Increasing,
    RepeatedOrDescending,
    EqualPrefix(Range<usize>),
}

impl MarkOrder {
    fn compare(previous: Option<(usize, &[u8])>, current: &[u8]) -> Self {
        let Some((start, previous)) = previous else {
            return Self::Increasing;
        };
        // A complete CBOR mark cannot be a proper prefix of another mark.
        // Its length bounds even a comparison that finishes after the cap.
        let len = previous.len().min(current.len());
        match current[..len].cmp(&previous[..len]) {
            Ordering::Less => Self::RepeatedOrDescending,
            Ordering::Greater => Self::Increasing,
            Ordering::Equal if len == previous.len() => Self::RepeatedOrDescending,
            Ordering::Equal => Self::EqualPrefix(start + len..start + previous.len()),
        }
    }
}

#[derive(Debug)]
struct MarkHead {
    bytes: [u8; 10],
    used: usize,
    index: u64,
}

impl MarkHead {
    fn new(prefix: &[u8], index: u64) -> Self {
        let mut bytes = [0; 10];
        bytes[..prefix.len()].copy_from_slice(prefix);
        Self {
            bytes,
            used: prefix.len(),
            index,
        }
    }

    fn receive(&mut self, tail: &[u8], offset: usize) -> Option<Result<(), WireError>> {
        // One array head (up to nine bytes) and the first child's initial byte.
        let needed = wire_head_width(self.bytes[0]) + 1;
        let count = (needed - self.used).min(tail.len());
        self.bytes[self.used..self.used + count].copy_from_slice(&tail[..count]);
        self.used += count;
        (self.used == needed)
            .then(|| mark_shape(Fields::at(&self.bytes[..needed], offset), self.index))
    }
}

impl OversizedResync {
    pub(in crate::v2) fn new(prefix: &[u8]) -> Self {
        debug_assert_eq!(prefix.len(), RESYNC_MAX_BYTES);
        let mut comparison = None;
        let finding = ResyncPrefix::read_fields(Fields::cut(prefix), false)
            .and_then(|fields| fields.read_tail(prefix, &mut comparison))
            .err()
            .unwrap_or(BYTE_LIMIT);
        Self {
            finding,
            comparison,
        }
    }

    /// Finish any mark head and comparison without retaining its body.
    pub(in crate::v2) fn receive(&mut self, prefix: &[u8], tail: &[u8]) {
        let Some(comparison) = &mut self.comparison else {
            return;
        };
        if let MarkOrder::EqualPrefix(remaining) = &mut comparison.order {
            comparison.order =
                MarkOrder::compare(Some((remaining.start, &prefix[remaining.clone()])), tail);
        }
        if let Some(head) = &mut comparison.pending_shape {
            match head.receive(tail, comparison.offset) {
                Some(Ok(())) => comparison.pending_shape = None,
                Some(Err(error)) => {
                    self.finding = error;
                    self.comparison = None;
                    return;
                }
                None => return,
            }
        }
        if matches!(comparison.order, MarkOrder::RepeatedOrDescending) {
            self.finding = WireError::new(MalformedReason::UnorderedOrRepeated, comparison.offset);
        } else if matches!(comparison.order, MarkOrder::EqualPrefix(_)) {
            return;
        }
        self.comparison = None;
    }

    pub(in crate::v2) const fn finding(&self) -> WireError {
        self.finding
    }
}

struct ResyncPrefix<'a> {
    header: Header<'a>,
    place: u64,
    fields: Fields<'a>,
}

pub(in crate::v2) fn resync_offset_from_prefix(bytes: &[u8]) -> Option<u64> {
    ResyncPrefix::read(bytes, false)
        .ok()
        .map(|prefix| prefix.place)
}

impl<'a> ResyncPrefix<'a> {
    fn read(bytes: &'a [u8], require_held_hash: bool) -> Result<Self, WireError> {
        Self::read_fields(Fields::new(bytes), require_held_hash)
    }

    fn read_fields(mut fields: Fields<'a>, require_held_hash: bool) -> Result<Self, WireError> {
        fields.record(11)?;
        fields.fixed_uint(RESYNC_KIND, MalformedReason::WrongType)?;
        fields.fixed_uint(GENERATION, MalformedReason::OutOfRange)?;
        let marker_offset = fields.offset();
        if fields.bytes_with_length(16, MalformedReason::OutOfRange)? != &PATTERN[4..] {
            return Err(WireError::new(MalformedReason::OutOfRange, marker_offset));
        }
        let (registry_version, hash_algorithm) =
            read_registry_hash(&mut fields, require_held_hash)?;
        let profile = read_profile(&mut fields)?;
        let lineage = read_lineage(&mut fields, hash_algorithm.get() == BLAKE3_256)?;
        let place = fields.uint()?;
        let header = Header {
            registry_version,
            hash_algorithm,
            profile,
            canonical: None,
            lineage,
            resync: None,
            identifier: None,
        };
        Ok(Self {
            header,
            place,
            fields,
        })
    }

    fn read_tail(
        mut self,
        bytes: &[u8],
        comparison: &mut Option<MarkComparison>,
    ) -> Result<(Header<'a>, &'a [u8], usize), WireError> {
        let holds_hash = self.header.hash_algorithm.get() == BLAKE3_256;
        let past = self.read_past()?;
        let (marks_ignored, hostile_scope) = read_marks(&mut self.fields, comparison, self.place)?;
        self.header.resync = Some(ResyncDeclaration {
            offset: self.place,
            past,
            marks_ignored,
            hostile_scope,
        });
        let identifier_offset = self.fields.offset();
        let stored = read_digest(&mut self.fields, holds_hash)?;
        let len = self.fields.offset();
        self.header.identifier = holds_hash.then(|| {
            let mut hasher = Hasher::new_derive_key(HEADER_CONTEXT);
            hasher.update(&[0x8a]);
            hasher.update(&bytes[1..identifier_offset]);
            *hasher.finalize().as_bytes()
        });
        Ok((self.header, stored, len))
    }

    fn read_past(&mut self) -> Result<Option<&'a [u8]>, WireError> {
        let holds_hash = self.header.hash_algorithm.get() == BLAKE3_256;
        self.fields.option(|fields| read_digest(fields, holds_hash))
    }
}

fn read_marks(
    fields: &mut Fields<'_>,
    comparison: &mut Option<MarkComparison>,
    declared_offset: u64,
) -> Result<(u64, bool), WireError> {
    let count = fields.array()?;
    let mut hostile_scope = false;
    let mut ignored = 0;
    let mut previous: Option<(usize, &[u8])> = None;
    for index in 0..count {
        let offset = fields.offset();
        let remaining = fields.remaining();
        if let Err(error) = mark_shape(*fields, index) {
            if error == BYTE_LIMIT && !remaining.is_empty() {
                *comparison = Some(MarkComparison {
                    offset,
                    order: MarkOrder::compare(previous, remaining),
                    pending_shape: Some(MarkHead::new(remaining, index)),
                });
            }
            return Err(error);
        }
        match MarkOrder::compare(previous, remaining) {
            MarkOrder::Increasing => {}
            MarkOrder::RepeatedOrDescending => {
                return Err(WireError::new(MalformedReason::UnorderedOrRepeated, offset));
            }
            order @ MarkOrder::EqualPrefix(_) => {
                *comparison = Some(MarkComparison {
                    offset,
                    order,
                    pending_shape: None,
                });
            }
        }
        fields.closed_value()?;
        let mark = &remaining[..fields.offset() - offset];
        // Only applicable marks can affect the scope. Placement of a byte
        // target is decided later against the file, independently of scope.
        match applicable_mark(mark, declared_offset) {
            None => ignored += 1,
            Some(ApplicableMark::Hostile(MarkTarget::Scope)) => hostile_scope = true,
            Some(_) => {}
        }
        previous = Some((offset, mark));
    }
    Ok((ignored, hostile_scope))
}

pub(in crate::v2) enum ApplicableMark {
    Hostile(MarkTarget),
    Diagnostic(ResyncDiagnostic),
}

pub(in crate::v2) enum MarkTarget {
    Scope,
    Bytes { offset: u64, length: u64 },
}

fn applicable_mark(mark: &[u8], declared_offset: u64) -> Option<ApplicableMark> {
    let mut fields = Fields::new(mark);
    let length = fields.array().ok()?;
    let kind = fields.uint().ok()?;
    let target = mark_target(&mut fields, declared_offset)?;
    let applicable = match (kind, length, target) {
        (1, 4, target) => {
            capacity_field(&mut fields)?;
            let mut previous = 0;
            for _ in 0..fields.array().ok()? {
                fields.record(2).ok()?;
                let field = capacity_field(&mut fields)?;
                if field <= previous {
                    return None;
                }
                previous = field;
                fields.uint().ok()?;
            }
            ApplicableMark::Hostile(target)
        }
        (2, 5, MarkTarget::Bytes { offset, length }) => {
            // P1-96 judges advice against the reader's registry, including
            // P2's registry 3 reasons even on older segment openers.
            let finding = fields.uint().ok()?;
            let reason = fields.option(Fields::uint).ok()?;
            if !(1..=53).contains(&finding)
                || reason.is_some_and(|reason| !(1..=105).contains(&reason))
            {
                return None;
            }
            let count = fields.uint().ok()?;
            ApplicableMark::Diagnostic(ResyncDiagnostic::ObservedDefect {
                offset,
                length,
                finding,
                reason,
                count,
            })
        }
        (3, 2, MarkTarget::Bytes { offset, length }) => {
            ApplicableMark::Diagnostic(ResyncDiagnostic::Filler { offset, length })
        }
        _ => return None,
    };
    fields.finish().ok()?;
    Some(applicable)
}

fn mark_target(fields: &mut Fields<'_>, declared_offset: u64) -> Option<MarkTarget> {
    match (fields.array().ok()?, fields.uint().ok()?) {
        (1, 1) => Some(MarkTarget::Scope),
        (3, 2) => {
            let start = fields.uint().ok()?;
            let length = fields.uint().ok()?;
            (length != 0 && start.checked_add(length)? <= declared_offset).then_some(
                MarkTarget::Bytes {
                    offset: start,
                    length,
                },
            )
        }
        _ => None,
    }
}

fn capacity_field(fields: &mut Fields<'_>) -> Option<u64> {
    let field = fields.uint().ok()?;
    // P2 capacity_field names the nine numeric fields, not access.
    (1..=9).contains(&field).then_some(field)
}

fn mark_shape(mut fields: Fields<'_>, index: u64) -> Result<(), WireError> {
    let offset = fields.offset();
    let length = fields.array()?;
    if length == 0 {
        return Err(WireError::new(MalformedReason::WrongType, offset));
    }
    match fields.remaining().first() {
        Some(&first) if first >> 5 == head::UNSIGNED && first & 31 < 28 => {}
        None if fields.head_crosses_cut() => return Err(BYTE_LIMIT),
        _ => return Err(WireError::new(MalformedReason::WrongType, offset)),
    }
    if index == MAX_MARKS {
        return Err(WireError::new(MalformedReason::OutOfRange, offset));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::ResyncScan;
    use crate::v2::{Item, PayloadBudget, PayloadCapacity, RESYNC_MAX_BYTES, ReadCapacity};

    /// Registry 3 extends the reasons a reader recognizes on a byte target.
    /// The first unknown code still leaves the advice inapplicable.
    #[test]
    fn observed_defect_advice_accepts_registry_three_reasons() {
        for reason in 99..=106 {
            // [observed_defect, [bytes, 0, 1], index_claim_failed, present(reason), 1].
            let mark = [0x85, 2, 0x83, 2, 0, 1, 18, 0x82, 2, 0x18, reason, 1];
            assert_eq!(super::applicable_mark(&mark, 1).is_some(), reason <= 105);
        }
    }

    #[test]
    fn a_wrong_place_is_rejected_before_structural_depth_admission() {
        let source =
            include_bytes!("../../../tests/fixtures/v2/P1/resync-first-byte-foreign.whole.bin");
        let candidate = Item::first(&source[2..]).unwrap().unwrap();
        let mut budget = PayloadBudget::new(ReadCapacity::default().payload);
        let mut decoy = ResyncScan::with_depth(candidate.bytes(), 0);
        assert!(decoy.scan(0..1, &mut budget).unwrap().is_none());
        assert!(decoy.take_depth_refusal().is_none());

        let mut scanner = ResyncScan::with_depth(source, 3);
        assert!(scanner.scan(0..3, &mut budget).unwrap().is_some());
    }

    #[test]
    fn a_truncated_resync_candidate_still_charges_at_its_place() {
        let bytes =
            include_bytes!("../../../tests/fixtures/v2/P1/resync-first-byte-foreign.whole.bin");
        let start = 2;
        let end = start + Item::first(&bytes[start..]).unwrap().unwrap().bytes().len();
        let mut truncated = ResyncScan::new(&bytes[..end - 1]);
        let mut budget = PayloadBudget::new(ReadCapacity::default().payload);
        assert!(truncated.scan(0..end, &mut budget).unwrap().is_none());
        assert!(truncated.scan(start..end, &mut budget).unwrap().is_none());
        assert_eq!(budget.charged(), RESYNC_MAX_BYTES as u64);

        let candidate = ResyncScan::new(&bytes[..end])
            .scan(0..end, &mut budget)
            .unwrap()
            .unwrap();
        assert_eq!(candidate.bytes, &bytes[start..end]);
        assert_eq!(budget.charged(), 2 * RESYNC_MAX_BYTES as u64);

        let mut budget = PayloadBudget::new(PayloadCapacity {
            decoded_bytes_per_read: RESYNC_MAX_BYTES as u64 - 1,
            ..ReadCapacity::default().payload
        });
        let refusal = ResyncScan::new(&bytes[..end - 1])
            .scan(0..end, &mut budget)
            .unwrap_err();
        assert_eq!(refusal.offset, start);
        assert_eq!(refusal.requested_total, RESYNC_MAX_BYTES as u64);
    }
}
