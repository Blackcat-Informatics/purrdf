// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Generic reader checks of a certification carrier.
//!
//! A generic read checks the carrier's grammar, limits, policy rows and
//! placement. It decodes no DER, hashes no prefix and evaluates no evidence;
//! those claims belong to the explicit certification operations.

use core::num::NonZeroU64;

use purrdf_hash::Domain;

use crate::v2::fields::Fields;
use crate::v2::forward::{ContentFinding, FrameFold, FrameFoldResult};
use crate::v2::{ContentError, ItemKind, MalformedReason, REGISTRY_VERSION, WireError};

/// The largest decoded certification payload, checked before parsing.
const MAX_PAYLOAD: usize = 1 << 20;
const DOMAIN: Domain = Domain::new(b"gts2 certification");
const MAX_CRLS: u64 = 16;
const DIGEST_WIDTH: usize = 64;
const ARCHIVE_WIDTH: usize = 32;

/// One labelled row of the statement's hash or signer list, as read.
#[derive(Clone, Copy)]
struct Row {
    offset: usize,
    tag_offset: usize,
    tag: u64,
    width: usize,
}

/// A list's offset and its first two rows.
#[derive(Clone, Copy)]
struct Rows {
    offset: usize,
    first: [Option<Row>; 2],
}

/// The statement fields that the policy checks compare after the grammar.
struct Statement {
    policy: u64,
    sequence: u64,
    sequence_offset: usize,
    hashes: Rows,
    signers: Rows,
}

/// Check a linked certification frame with a verified payload in a whole
/// input, at `offset` with `length` bytes.
///
/// `first` states that the frame is the first ordinary frame of its
/// segment, and `registry` is the version its segment declares. Requires the
/// minimal header at a nonzero offset immediately before the frame, the
/// payload checks of [`check_payload`], and a plain unsigned commit of count
/// one with an empty payload that ends the segment.
/// The commit is judged when it or a contrary item is complete. The end of
/// the input judges it only when `declared_end` states that the input ends
/// there, not where a source read failed; a torn following item keeps only
/// its own finding. The segment ends at the next item the reader classifies
/// as an opener, whose own header fields are judged in its segment.
///
/// # Errors
/// Returns the first violation, with its offset in the payload, or the
/// unknown value a newer registry allows.
pub(in crate::v2) fn check_carrier(
    bytes: &[u8],
    (offset, length): (usize, usize),
    first: bool,
    payload: &[u8],
    (registry, declared_end, items_left, depth): (NonZeroU64, bool, u64, Option<usize>),
) -> Result<(), ContentError> {
    let header = &crate::v2::snapshot::transport::HEADER;
    let header_offset = offset.checked_sub(header.len()).filter(|&start| {
        first && start != 0 && bytes.get(start..offset) == Some(header.as_slice())
    });
    let Some(header_offset) = header_offset else {
        return Err(ContentError::Malformed(PLACEMENT));
    };
    check_payload(payload, header_offset as u64, registry)?;
    let end = offset.saturating_add(length);
    let tail = bytes.get(end..).unwrap_or_default();
    if closes_segment(tail, (registry, declared_end, items_left, depth)) == Some(false) {
        return Err(ContentError::Malformed(PLACEMENT));
    }
    Ok(())
}

/// Whether the items after a certification frame are its commit and then
/// the end of the segment. `None` when a torn item or input that ends
/// without `declared_end` prevents the judgement, as does an item beyond the
/// `items_left` the read still admits: the reader stops before delimiting it.
fn closes_segment(
    tail: &[u8],
    (registry, declared_end, items_left, depth): (NonZeroU64, bool, u64, Option<usize>),
) -> Option<bool> {
    use crate::v2::Item;
    // An item past the budget is never delimited, so no item of the tail is
    // decoded once the budget is spent.
    if items_left == 0 {
        return (tail.is_empty() && declared_end).then_some(false);
    }
    // No scan here stands deeper than the format admits, whatever bound the
    // reader supplies.
    let limit = depth.map_or(crate::v2::NESTING_LIMIT, |depth| {
        depth.min(crate::v2::NESTING_LIMIT)
    });
    let first = |bytes| Item::first_with_depth(bytes, limit);
    // A depth refusal withholds the judgement, as a torn item does.
    let commit = match first(tail) {
        Ok(Some(item)) => item,
        Ok(None) => return declared_end.then_some(false),
        Err(_) => return None,
    };
    if !commit
        .frame()
        .ok()
        .flatten()
        .is_some_and(|frame| closing_commit(&frame))
    {
        return Some(false);
    }
    match first(&tail[commit.bytes().len()..]) {
        Ok(Some(_)) if items_left < 2 => None,
        Ok(Some(next)) => Some(matches!(
            next.classify(registry),
            Ok(ItemKind::Header | ItemKind::Resync)
        )),
        Ok(None) => declared_end.then_some(true),
        Err(_) => None,
    }
}

/// Whether a frame is the plain unsigned commit of count one with an empty
/// payload and the empty signature list that a certification carrier
/// requires.
pub(in crate::v2) fn closing_commit(frame: &crate::v2::FrameEnvelope<'_>) -> bool {
    use crate::v2::{FrameField, FrameType};
    let count = Fields::new(frame.field(FrameField::Content))
        .count_and_digest()
        .map(|(count, _)| count);
    frame.field(FrameField::FrameType) == [FrameType::Commit as u8]
        && frame.field(FrameField::Storage) == [0x81, 1]
        && frame.field(FrameField::Payload) == [0x40]
        && frame.field(FrameField::Signatures) == [0x80]
        && count == Ok(1)
}

/// The placement judgement of a certification whose segment is still
/// arriving. A forward prefix gains the finding when a contrary item or the
/// next opener arrives, and holds no finding while the judgement is open.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::v2) enum Placement {
    /// No certification awaits its commit or segment end.
    #[default]
    Settled,
    /// The certification at this position awaits its commit.
    Commit(u64),
    /// The certification at this position awaits the end of its segment.
    End(u64),
}

impl Placement {
    /// Observe the next complete item of the segment. Returns the
    /// certification's position when the item contradicts its placement.
    pub(in crate::v2) const fn item(&mut self, closing_commit: bool) -> Option<u64> {
        let (next, finding) = match *self {
            Self::Settled => (Self::Settled, None),
            Self::Commit(position) if closing_commit => (Self::End(position), None),
            Self::Commit(position) | Self::End(position) => (Self::Settled, Some(position)),
        };
        *self = next;
        finding
    }

    /// The segment ended at an opener. Returns the certification's position
    /// when its commit never arrived.
    pub(in crate::v2) const fn segment_end(&mut self) -> Option<u64> {
        let finding = match *self {
            Self::Commit(position) => Some(position),
            Self::Settled | Self::End(_) => None,
        };
        *self = Self::Settled;
        finding
    }
}

/// A certification's placement judgement with the fold record it was
/// delivered under, so a contrary item can replace that record.
#[derive(Clone, Debug, Default)]
pub(in crate::v2) struct Carrier {
    placement: Placement,
    record: Option<FrameFoldResult>,
}

impl Carrier {
    /// Await the commit of the certification delivered as `record`.
    pub(in crate::v2) fn arm(&mut self, record: FrameFoldResult) {
        self.placement = Placement::Commit(record.position);
        self.record = Some(record);
    }

    /// Observe the next complete item of the segment. Returns the
    /// certification's replacement record when the item contradicts its
    /// placement.
    pub(in crate::v2) fn item(&mut self, closing_commit: bool) -> Option<FrameFoldResult> {
        let found = self.placement.item(closing_commit);
        self.settle(found)
    }

    /// The segment ended at an opener. Returns the replacement record when
    /// the commit never arrived.
    pub(in crate::v2) fn segment_end(&mut self) -> Option<FrameFoldResult> {
        let found = self.placement.segment_end();
        self.settle(found)
    }

    /// The replacement record a declared end of the input gives a
    /// certification still awaiting its commit. The live state is unchanged,
    /// so a later commit can still settle the placement.
    pub(in crate::v2) fn at_declared_end(&self) -> Option<FrameFoldResult> {
        match (self.placement, &self.record) {
            (Placement::Commit(_), Some(record)) => Some(misplaced(record)),
            _ => None,
        }
    }

    fn settle(&mut self, found: Option<u64>) -> Option<FrameFoldResult> {
        if self.placement != Placement::Settled {
            return None;
        }
        let record = self.record.take()?;
        found.map(|_| misplaced(&record))
    }
}

/// A certification's record once its placement is contrary: opaque, with the
/// placement as its content finding.
fn misplaced(record: &FrameFoldResult) -> FrameFoldResult {
    let finding = ContentFinding::Malformed(PLACEMENT);
    let mut record = record.clone();
    record.state = FrameFold::Opaque(finding.reason());
    record.findings.content = Some(finding);
    record
}

/// The finding a contrary placement reports at the certification.
pub(in crate::v2) const PLACEMENT: WireError =
    WireError::new(MalformedReason::ForbiddenCombination, 0);

/// Check a verified certification payload whose minimal header starts at
/// `header_offset`, in a segment declaring `registry`.
///
/// Applies the 1 MiB limit, the deterministic grammar of the record and its
/// embedded statement in wire order, and then the policy's hash rows, signer
/// rows, signature count, timestamp presence and revocation-list bound.
/// Under a registry newer than this reader's, a nonzero revision other than
/// one and a row tag other than one or two are unknown values (P2-62).
///
/// # Errors
/// Returns the first violation, with its offset in the payload, or the
/// first unknown value.
pub(in crate::v2) fn check_payload(
    payload: &[u8],
    header_offset: u64,
    registry: NonZeroU64,
) -> Result<(), ContentError> {
    if payload.len() > MAX_PAYLOAD {
        return Err(WireError::new(MalformedReason::OutOfRange, 0).into());
    }
    let newer = registry.get() > REGISTRY_VERSION;
    let mut fields = Fields::new(payload);
    fields.record(4)?;
    let statement = fields.bytes()?;
    let statement = check_statement(
        Fields::at(statement, fields.offset() - statement.len()),
        header_offset,
        newer,
    )?;
    let archival = statement.policy == 2;
    let rows = 1 + u64::from(archival);
    // List counts are judged at the list head, before any element.
    let signatures_offset = fields.offset();
    if fields.array()? != rows {
        return Err(WireError::new(MalformedReason::InconsistentCounts, signatures_offset).into());
    }
    for _ in 0..rows {
        fields.bytes()?;
    }
    let timestamp_offset = fields.offset();
    let timestamp = fields.option(Fields::bytes)?.is_some();
    if timestamp != archival {
        return Err(WireError::new(MalformedReason::ForbiddenCombination, timestamp_offset).into());
    }
    let crls_offset = fields.offset();
    let crls = fields.array()?;
    if crls > MAX_CRLS {
        return Err(WireError::new(MalformedReason::OutOfRange, crls_offset).into());
    }
    if !archival {
        if statement.sequence != 1 {
            return Err(WireError::new(
                MalformedReason::ForbiddenCombination,
                statement.sequence_offset,
            )
            .into());
        }
        if crls != 0 {
            return Err(WireError::new(MalformedReason::InconsistentCounts, crls_offset).into());
        }
    }
    for _ in 0..crls {
        fields.bytes()?;
    }
    fields.finish()?;
    check_rows(statement.hashes, newer)?;
    check_rows(statement.signers, newer)
}

fn check_statement(
    mut fields: Fields<'_>,
    header_offset: u64,
    newer: bool,
) -> Result<Statement, ContentError> {
    use MalformedReason::{
        ForbiddenCombination, InconsistentCounts, OutOfRange, UnregisteredValue, WrongLength,
    };
    fields.record(10)?;
    let at = fields.offset();
    if fields.text()? != DOMAIN.as_str() {
        return Err(WireError::new(ForbiddenCombination, at).into());
    }
    let at = fields.offset();
    match fields.uint()? {
        1 => {}
        code @ 2.. if newer => {
            return Err(ContentError::UnknownEnumeration { code, offset: at });
        }
        _ => return Err(WireError::new(OutOfRange, at).into()),
    }
    let at = fields.offset();
    let policy = fields.uint()?;
    if !matches!(policy, 1 | 2) {
        return Err(WireError::new(UnregisteredValue, at).into());
    }
    fields.bytes_with_length(ARCHIVE_WIDTH as u64, WrongLength)?;
    let at = fields.offset();
    if !(1..=255).contains(&fields.text()?.len()) {
        return Err(WireError::new(OutOfRange, at).into());
    }
    let sequence_offset = fields.offset();
    let sequence = fields.positive(OutOfRange)?.get();
    let at = fields.offset();
    let previous = fields.option(|fields| {
        fields.record(4)?;
        let offset = fields.uint()?;
        let at = fields.offset();
        let length = fields.positive(OutOfRange)?.get();
        fields.bytes_with_length(DIGEST_WIDTH as u64, WrongLength)?;
        fields.bytes_with_length(DIGEST_WIDTH as u64, WrongLength)?;
        Ok((offset, length, at))
    })?;
    if previous.is_some() != (sequence > 1) {
        return Err(WireError::new(ForbiddenCombination, at).into());
    }
    if let Some((offset, length, at)) = previous
        && offset
            .checked_add(length)
            .is_none_or(|end| end > header_offset)
    {
        return Err(WireError::new(OutOfRange, at).into());
    }
    let at = fields.offset();
    if fields.uint()? != header_offset {
        return Err(WireError::new(InconsistentCounts, at).into());
    }
    let rows = 1 + u64::from(policy == 2);
    let hashes = read_rows(&mut fields, rows)?;
    let signers = read_rows(&mut fields, rows)?;
    fields.finish()?;
    Ok(Statement {
        policy,
        sequence,
        sequence_offset,
        hashes,
        signers,
    })
}

/// Read a list of `[tag, bytes]` rows for shape, retaining the first two. A
/// count other than `expected` is reported at the list head, before any row.
fn read_rows(fields: &mut Fields<'_>, expected: u64) -> Result<Rows, WireError> {
    let offset = fields.offset();
    let count = fields.array()?;
    if count != expected {
        return Err(WireError::new(MalformedReason::InconsistentCounts, offset));
    }
    let mut first = [None; 2];
    for index in 0..count {
        let at = fields.offset();
        fields.record(2)?;
        let tag_offset = fields.offset();
        let tag = fields.uint()?;
        let width = fields.bytes()?.len();
        if let Some(slot) = usize::try_from(index).ok().and_then(|i| first.get_mut(i)) {
            *slot = Some(Row {
                offset: at,
                tag_offset,
                tag,
                width,
            });
        }
    }
    Ok(Rows { offset, first })
}

/// Compare one row list, whose count the policy already fixed, with the
/// policy: widths and tags, then order, then the exact list. Under a `newer` registry a nonzero tag other
/// than one or two is an unknown value.
fn check_rows(rows: Rows, newer: bool) -> Result<(), ContentError> {
    use MalformedReason::{
        ForbiddenCombination, UnorderedOrRepeated, UnregisteredValue, WrongLength,
    };
    let present = rows.first.iter().flatten();
    for row in present.clone() {
        if row.width != DIGEST_WIDTH {
            return Err(WireError::new(WrongLength, row.offset).into());
        }
        match row.tag {
            1 | 2 => {}
            code @ 3.. if newer => {
                return Err(ContentError::UnknownEnumeration {
                    code,
                    offset: row.tag_offset,
                });
            }
            _ => return Err(WireError::new(UnregisteredValue, row.offset).into()),
        }
    }
    if let [Some(first), Some(second)] = rows.first
        && first.tag >= second.tag
    {
        return Err(WireError::new(UnorderedOrRepeated, second.offset).into());
    }
    if present.zip(1..).any(|(row, required)| row.tag != required) {
        return Err(WireError::new(ForbiddenCombination, rows.offset).into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// P1 section 6.3a and the item limit: an item of the tail that stands
    /// deeper than the read's bound, or that lies past the items the read
    /// still admits, is never delimited, so the placement judgement is
    /// withheld. The neighbour, a contrary item within both bounds, is judged.
    #[test]
    fn the_placement_judgement_is_withheld_for_an_item_the_read_does_not_delimit() {
        let registry = NonZeroU64::new(3).unwrap();
        let state = |tail: &[u8], items_left, depth| {
            closes_segment(tail, (registry, true, items_left, depth))
        };
        let mut deep = vec![0x81; 40];
        deep.push(0);
        assert_eq!(state(&deep, 8, Some(32)), None, "deeper than the bound");
        // Past the format's nesting limit, a reader that imposes no bound of
        // its own still withholds the judgement: 1024 arrays put the leaf at
        // depth 1025. The neighbour of 1023 arrays stands within the limit.
        let mut beyond = vec![0x81; 1024];
        beyond.push(0);
        assert_eq!(
            state(&beyond, 8, None),
            None,
            "deeper than the format admits"
        );
        let mut within = vec![0x81; 1023];
        within.push(0);
        assert_eq!(state(&within, 8, None), Some(false), "within the format");
        let shallow = [0x81, 0];
        assert_eq!(
            state(&shallow, 8, Some(32)),
            Some(false),
            "within the bound"
        );
        assert_eq!(state(&shallow, 0, Some(32)), None, "past the item budget");
        assert_eq!(state(&[], 0, Some(32)), Some(false), "no item at all");
    }
}
