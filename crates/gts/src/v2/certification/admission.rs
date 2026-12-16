// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Generic reader checks of a certification carrier.
//!
//! A generic read checks the carrier's grammar, limits, policy rows and
//! placement. It decodes no DER, hashes no prefix and evaluates no evidence;
//! those claims belong to the explicit certification operations.

use purrdf_hash::Domain;

use crate::v2::fields::Fields;
use crate::v2::{MalformedReason, WireError};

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
    tag: u64,
    width: usize,
}

/// A list's encoded count, its offset and its first two rows.
#[derive(Clone, Copy)]
struct Rows {
    offset: usize,
    count: u64,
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
/// segment. Requires the minimal header at a nonzero offset immediately
/// before the frame, the payload checks of [`check_payload`], and a plain
/// unsigned commit of count one with an empty payload that ends the segment.
/// The commit is judged when it or a contrary item is complete; a torn
/// following item keeps only its own finding.
///
/// # Errors
/// Returns the first violation, with its offset in the payload.
pub(in crate::v2) fn check_carrier(
    bytes: &[u8],
    (offset, length): (usize, usize),
    first: bool,
    payload: &[u8],
) -> Result<(), WireError> {
    let header = &crate::v2::snapshot::transport::HEADER;
    let header_offset = offset.checked_sub(header.len()).filter(|&start| {
        first && start != 0 && bytes.get(start..offset) == Some(header.as_slice())
    });
    let Some(header_offset) = header_offset else {
        return Err(WireError::new(MalformedReason::ForbiddenCombination, 0));
    };
    check_payload(payload, header_offset as u64)?;
    let end = offset.saturating_add(length);
    if closes_segment(bytes.get(end..).unwrap_or_default()) == Some(false) {
        return Err(WireError::new(MalformedReason::ForbiddenCombination, 0));
    }
    Ok(())
}

/// Whether the items after a certification frame are its commit and then
/// the end of the segment. `None` when a torn item prevents the judgement.
fn closes_segment(tail: &[u8]) -> Option<bool> {
    use crate::v2::Item;
    let commit = match Item::first(tail) {
        Ok(Some(item)) => item,
        Ok(None) => return Some(false),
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
    match Item::first(&tail[commit.bytes().len()..]) {
        Ok(Some(next)) => Some(super::valid_opener(next)),
        Ok(None) => Some(true),
        Err(_) => None,
    }
}

/// Whether a frame is the plain unsigned commit of count one with an empty
/// payload that a certification carrier requires.
pub(in crate::v2) fn closing_commit(frame: &crate::v2::FrameEnvelope<'_>) -> bool {
    use crate::v2::{FrameField, FrameType};
    let count = Fields::new(frame.field(FrameField::Content))
        .count_and_digest()
        .map(|(count, _)| count);
    frame.field(FrameField::FrameType) == [FrameType::Commit as u8]
        && frame.field(FrameField::Storage) == [0x81, 1]
        && frame.field(FrameField::Payload) == [0x40]
        && frame.field_length(FrameField::Signatures) == 1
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

/// The finding a contrary placement reports at the certification.
pub(in crate::v2) const PLACEMENT: WireError =
    WireError::new(MalformedReason::ForbiddenCombination, 0);

/// Check a verified certification payload whose minimal header starts at
/// `header_offset`.
///
/// Applies the 1 MiB limit, the deterministic grammar of the record and its
/// embedded statement in wire order, and then the policy's hash rows, signer
/// rows, signature count, timestamp presence and revocation-list bound.
///
/// # Errors
/// Returns the first violation, with its offset in the payload.
pub(in crate::v2) fn check_payload(payload: &[u8], header_offset: u64) -> Result<(), WireError> {
    if payload.len() > MAX_PAYLOAD {
        return Err(WireError::new(MalformedReason::OutOfRange, 0));
    }
    let mut fields = Fields::new(payload);
    fields.record(4)?;
    let statement = fields.bytes()?;
    let statement = check_statement(
        Fields::at(statement, fields.offset() - statement.len()),
        header_offset,
    )?;
    let signatures_offset = fields.offset();
    let signatures = fields.array()?;
    for _ in 0..signatures {
        fields.bytes()?;
    }
    let timestamp_offset = fields.offset();
    let timestamp = fields.option(Fields::bytes)?.is_some();
    let crls_offset = fields.offset();
    let crls = fields.array()?;
    for _ in 0..crls {
        fields.bytes()?;
    }
    fields.finish()?;

    let archival = statement.policy == 2;
    let rows = 1 + u64::from(archival);
    check_rows(statement.hashes, rows)?;
    check_rows(statement.signers, rows)?;
    if signatures != rows {
        return Err(WireError::new(
            MalformedReason::InconsistentCounts,
            signatures_offset,
        ));
    }
    if timestamp != archival {
        return Err(WireError::new(
            MalformedReason::ForbiddenCombination,
            timestamp_offset,
        ));
    }
    if crls > MAX_CRLS {
        return Err(WireError::new(MalformedReason::OutOfRange, crls_offset));
    }
    if !archival {
        if statement.sequence != 1 {
            return Err(WireError::new(
                MalformedReason::ForbiddenCombination,
                statement.sequence_offset,
            ));
        }
        if crls != 0 {
            return Err(WireError::new(
                MalformedReason::InconsistentCounts,
                crls_offset,
            ));
        }
    }
    Ok(())
}

fn check_statement(mut fields: Fields<'_>, header_offset: u64) -> Result<Statement, WireError> {
    use MalformedReason::{
        ForbiddenCombination, InconsistentCounts, OutOfRange, UnregisteredValue, WrongLength,
    };
    fields.record(10)?;
    let at = fields.offset();
    if fields.text()? != DOMAIN.as_str() {
        return Err(WireError::new(ForbiddenCombination, at));
    }
    fields.fixed_uint(1, OutOfRange)?;
    let at = fields.offset();
    let policy = fields.uint()?;
    if !matches!(policy, 1 | 2) {
        return Err(WireError::new(UnregisteredValue, at));
    }
    fields.bytes_with_length(ARCHIVE_WIDTH as u64, WrongLength)?;
    let at = fields.offset();
    if !(1..=255).contains(&fields.text()?.len()) {
        return Err(WireError::new(OutOfRange, at));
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
        return Err(WireError::new(ForbiddenCombination, at));
    }
    if let Some((offset, length, at)) = previous
        && offset
            .checked_add(length)
            .is_none_or(|end| end > header_offset)
    {
        return Err(WireError::new(OutOfRange, at));
    }
    let at = fields.offset();
    if fields.uint()? != header_offset {
        return Err(WireError::new(InconsistentCounts, at));
    }
    let hashes = read_rows(&mut fields)?;
    let signers = read_rows(&mut fields)?;
    fields.finish()?;
    Ok(Statement {
        policy,
        sequence,
        sequence_offset,
        hashes,
        signers,
    })
}

/// Read a list of `[tag, bytes]` rows for shape, retaining the first two.
fn read_rows(fields: &mut Fields<'_>) -> Result<Rows, WireError> {
    let offset = fields.offset();
    let count = fields.array()?;
    let mut first = [None; 2];
    for index in 0..count {
        let at = fields.offset();
        fields.record(2)?;
        let tag = fields.uint()?;
        let width = fields.bytes()?.len();
        if let Some(slot) = usize::try_from(index).ok().and_then(|i| first.get_mut(i)) {
            *slot = Some(Row {
                offset: at,
                tag,
                width,
            });
        }
    }
    Ok(Rows {
        offset,
        count,
        first,
    })
}

/// Compare one row list with the policy: count, then widths and tags, then
/// order, then the exact list.
fn check_rows(rows: Rows, expected: u64) -> Result<(), WireError> {
    use MalformedReason::{
        ForbiddenCombination, InconsistentCounts, UnorderedOrRepeated, UnregisteredValue,
        WrongLength,
    };
    if rows.count != expected {
        return Err(WireError::new(InconsistentCounts, rows.offset));
    }
    let present = rows.first.iter().flatten();
    for row in present.clone() {
        if row.width != DIGEST_WIDTH {
            return Err(WireError::new(WrongLength, row.offset));
        }
        if !matches!(row.tag, 1 | 2) {
            return Err(WireError::new(UnregisteredValue, row.offset));
        }
    }
    if let [Some(first), Some(second)] = rows.first
        && first.tag >= second.tag
    {
        return Err(WireError::new(UnorderedOrRepeated, second.offset));
    }
    if present.zip(1..).any(|(row, required)| row.tag != required) {
        return Err(WireError::new(ForbiddenCombination, rows.offset));
    }
    Ok(())
}
