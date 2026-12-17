// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The roll-set catalogue: one record per sealed member of a roll set.
//!
//! A catalogue is an append-only sequence of records. Each record is a `u32`
//! little-endian payload length followed by the payload: the identity as a
//! `u16` length and its UTF-8 bytes, then the ordinal, the receipt bounds, the
//! event bounds, the record count and the digest of the sealed unit, with every
//! integer little-endian. The reader returns the members in append order and
//! reports a torn final record as [`RollSetError::Truncated`].

use std::collections::BTreeSet;
use std::fmt;
use std::io::{self, Write};
use std::num::NonZeroU64;

use super::DIGEST_LENGTH;

/// Bytes of the length prefix that opens every record.
const PREFIX_BYTES: usize = 4;
/// Bytes of the identity length field inside a record.
const IDENTITY_LENGTH_BYTES: usize = 2;
/// Bytes of the fixed fields that follow the identity inside a record.
const FIXED_BYTES: usize = 8 * 6 + DIGEST_LENGTH;

/// Why a catalogue value, record or write is refused.
#[derive(Debug)]
#[non_exhaustive]
pub enum RollSetError {
    /// The identity is empty.
    EmptyIdentity,
    /// The identity is longer than a record can hold.
    IdentityTooLong {
        /// The byte length supplied.
        bytes: usize,
    },
    /// The interval starts after it ends.
    InvalidBounds {
        /// The supplied first time.
        first: u64,
        /// The supplied last time.
        last: u64,
    },
    /// The member records no event: a sealed unit holds at least one record.
    NoRecords,
    /// A member with this identity is already in the catalogue.
    Duplicate(MemberIdentity),
    /// The catalogue ends inside the record that starts at `offset`.
    Truncated {
        /// Byte offset of the torn record.
        offset: usize,
    },
    /// The record that starts at `offset` does not follow the record grammar.
    Malformed {
        /// Byte offset of the malformed record.
        offset: usize,
    },
    /// The sink refused a write.
    Io(io::Error),
}

impl fmt::Display for RollSetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyIdentity => f.write_str("the member identity is empty"),
            Self::IdentityTooLong { bytes } => {
                write!(
                    f,
                    "the member identity is {bytes} bytes, more than a record holds"
                )
            }
            Self::InvalidBounds { first, last } => {
                write!(f, "the interval starts at {first} after it ends at {last}")
            }
            Self::NoRecords => f.write_str("the member records no event"),
            Self::Duplicate(identity) => {
                write!(
                    f,
                    "a member named {} is already in the catalogue",
                    identity.as_str()
                )
            }
            Self::Truncated { offset } => {
                write!(f, "the catalogue ends inside the record at byte {offset}")
            }
            Self::Malformed { offset } => {
                write!(
                    f,
                    "the record at byte {offset} does not follow the catalogue grammar"
                )
            }
            Self::Io(error) => write!(f, "the catalogue sink refused a write: {error}"),
        }
    }
}

impl std::error::Error for RollSetError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

/// The stable identity of a member of a roll set.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct MemberIdentity(Box<str>);

impl MemberIdentity {
    /// Names a member.
    ///
    /// # Errors
    /// Returns [`RollSetError::EmptyIdentity`] for an empty name and
    /// [`RollSetError::IdentityTooLong`] for one longer than `u16::MAX` bytes.
    pub fn new(name: &str) -> Result<Self, RollSetError> {
        if name.is_empty() {
            return Err(RollSetError::EmptyIdentity);
        }
        if name.len() > usize::from(u16::MAX) {
            return Err(RollSetError::IdentityTooLong { bytes: name.len() });
        }
        Ok(Self(name.into()))
    }

    /// The name of the member.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A closed interval of times whose first time does not follow its last.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bounds {
    first: u64,
    last: u64,
}

impl Bounds {
    /// Bounds an interval from its first and last times, both included.
    ///
    /// # Errors
    /// Returns [`RollSetError::InvalidBounds`] when `first` is after `last`.
    pub const fn new(first: u64, last: u64) -> Result<Self, RollSetError> {
        if first > last {
            return Err(RollSetError::InvalidBounds { first, last });
        }
        Ok(Self { first, last })
    }

    /// The first time of the interval.
    #[must_use]
    pub const fn first(self) -> u64 {
        self.first
    }

    /// The last time of the interval.
    #[must_use]
    pub const fn last(self) -> u64 {
        self.last
    }

    /// Whether the two intervals share a time. Equal endpoints overlap.
    #[must_use]
    pub const fn overlaps(self, other: Self) -> bool {
        self.first <= other.last && other.first <= self.last
    }
}

/// One sealed member of a roll set, as the catalogue records it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RollSetMember {
    identity: MemberIdentity,
    ordinal: u64,
    receipt: Bounds,
    events: Bounds,
    records: NonZeroU64,
    digest: [u8; DIGEST_LENGTH],
}

impl RollSetMember {
    /// Records a sealed member.
    ///
    /// # Errors
    /// Returns [`RollSetError::NoRecords`] when `records` is zero.
    pub fn new(
        identity: MemberIdentity,
        ordinal: u64,
        receipt: Bounds,
        events: Bounds,
        records: u64,
        digest: [u8; DIGEST_LENGTH],
    ) -> Result<Self, RollSetError> {
        let records = NonZeroU64::new(records).ok_or(RollSetError::NoRecords)?;
        Ok(Self {
            identity,
            ordinal,
            receipt,
            events,
            records,
            digest,
        })
    }

    /// The stable identity of the member.
    #[must_use]
    pub const fn identity(&self) -> &MemberIdentity {
        &self.identity
    }

    /// The ordinal of the member within its roll set.
    #[must_use]
    pub const fn ordinal(&self) -> u64 {
        self.ordinal
    }

    /// The first and last receipt times of the member.
    #[must_use]
    pub const fn receipt(&self) -> Bounds {
        self.receipt
    }

    /// The first and last event times of the member, kept apart from its receipt bounds.
    #[must_use]
    pub const fn events(&self) -> Bounds {
        self.events
    }

    /// The number of records in the sealed unit.
    #[must_use]
    pub const fn records(&self) -> NonZeroU64 {
        self.records
    }

    /// The digest of the sealed unit.
    #[must_use]
    pub const fn digest(&self) -> &[u8; DIGEST_LENGTH] {
        &self.digest
    }

    fn encode(&self, out: &mut Vec<u8>) {
        let identity = self.identity.as_str().as_bytes();
        let payload = IDENTITY_LENGTH_BYTES + identity.len() + FIXED_BYTES;
        // The identity length is at most `u16::MAX` by construction, and the
        // payload length at most `u16::MAX` plus the fixed fields, far below `u32::MAX`.
        out.extend_from_slice(&u32::try_from(payload).unwrap_or(u32::MAX).to_le_bytes());
        out.extend_from_slice(
            &u16::try_from(identity.len())
                .unwrap_or(u16::MAX)
                .to_le_bytes(),
        );
        out.extend_from_slice(identity);
        out.extend_from_slice(&self.ordinal.to_le_bytes());
        out.extend_from_slice(&self.receipt.first.to_le_bytes());
        out.extend_from_slice(&self.receipt.last.to_le_bytes());
        out.extend_from_slice(&self.events.first.to_le_bytes());
        out.extend_from_slice(&self.events.last.to_le_bytes());
        out.extend_from_slice(&self.records.get().to_le_bytes());
        out.extend_from_slice(&self.digest);
    }
}

/// Appends members to a catalogue, refusing a second member with the same identity.
#[derive(Debug)]
pub struct RollSetWriter<W: Write> {
    sink: W,
    identities: BTreeSet<MemberIdentity>,
}

impl<W: Write> RollSetWriter<W> {
    /// Starts appending to a catalogue whose members are `existing`, in the
    /// order they were read from it.
    pub fn new(sink: W, existing: &[RollSetMember]) -> Self {
        Self {
            sink,
            identities: existing.iter().map(|m| m.identity.clone()).collect(),
        }
    }

    /// Appends one member and flushes the sink. A refused member writes no bytes.
    ///
    /// # Errors
    /// Returns [`RollSetError::Duplicate`] when the identity is already recorded,
    /// and [`RollSetError::Io`] when the sink refuses the write or the flush.
    pub fn append(&mut self, member: &RollSetMember) -> Result<(), RollSetError> {
        if self.identities.contains(&member.identity) {
            return Err(RollSetError::Duplicate(member.identity.clone()));
        }
        let mut bytes = Vec::new();
        member.encode(&mut bytes);
        self.sink.write_all(&bytes).map_err(RollSetError::Io)?;
        self.sink.flush().map_err(RollSetError::Io)?;
        self.identities.insert(member.identity.clone());
        Ok(())
    }

    /// Returns the sink.
    pub fn into_inner(self) -> W {
        self.sink
    }
}

/// Reads every member of a catalogue, in append order.
///
/// # Errors
/// Returns [`RollSetError::Truncated`] for a final record that ends early,
/// [`RollSetError::Malformed`] for a record outside the grammar, and
/// [`RollSetError::Duplicate`] for a repeated identity.
pub fn read_members(bytes: &[u8]) -> Result<Vec<RollSetMember>, RollSetError> {
    let mut members = Vec::new();
    let mut identities = BTreeSet::new();
    let mut offset = 0;
    while offset < bytes.len() {
        let rest = &bytes[offset..];
        let Some(prefix) = rest.get(..PREFIX_BYTES) else {
            return Err(RollSetError::Truncated { offset });
        };
        let payload_len = u32::from_le_bytes([prefix[0], prefix[1], prefix[2], prefix[3]]);
        let Some(payload) = rest
            .get(PREFIX_BYTES..)
            .and_then(|after| after.get(..usize::try_from(payload_len).ok()?))
        else {
            return Err(RollSetError::Truncated { offset });
        };
        let member = decode(payload).ok_or(RollSetError::Malformed { offset })?;
        if !identities.insert(member.identity.clone()) {
            return Err(RollSetError::Duplicate(member.identity));
        }
        members.push(member);
        offset += PREFIX_BYTES + payload.len();
    }
    Ok(members)
}

fn decode(payload: &[u8]) -> Option<RollSetMember> {
    let identity_len = usize::from(u16::from_le_bytes(
        payload.get(..IDENTITY_LENGTH_BYTES)?.try_into().ok()?,
    ));
    let rest = payload.get(IDENTITY_LENGTH_BYTES..)?;
    if rest.len() != identity_len + FIXED_BYTES {
        return None;
    }
    let (name, fixed) = rest.split_at(identity_len);
    let identity = MemberIdentity::new(std::str::from_utf8(name).ok()?).ok()?;
    let word = |at: usize| -> Option<u64> {
        Some(u64::from_le_bytes(fixed.get(at..at + 8)?.try_into().ok()?))
    };
    let receipt = Bounds::new(word(8)?, word(16)?).ok()?;
    let events = Bounds::new(word(24)?, word(32)?).ok()?;
    let digest: [u8; DIGEST_LENGTH] = fixed.get(48..48 + DIGEST_LENGTH)?.try_into().ok()?;
    RollSetMember::new(identity, word(0)?, receipt, events, word(40)?, digest).ok()
}

/// The members whose receipt bounds overlap `query`, in the order given.
pub fn select_by_receipt(
    members: &[RollSetMember],
    query: Bounds,
) -> impl Iterator<Item = &RollSetMember> {
    members.iter().filter(move |m| m.receipt.overlaps(query))
}

/// The members whose event bounds overlap `query`, in the order given.
pub fn select_by_events(
    members: &[RollSetMember],
    query: Bounds,
) -> impl Iterator<Item = &RollSetMember> {
    members.iter().filter(move |m| m.events.overlaps(query))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(name: &str, ordinal: u64, receipt: (u64, u64), events: (u64, u64)) -> RollSetMember {
        RollSetMember::new(
            MemberIdentity::new(name).unwrap(),
            ordinal,
            Bounds::new(receipt.0, receipt.1).unwrap(),
            Bounds::new(events.0, events.1).unwrap(),
            3,
            [ordinal as u8; DIGEST_LENGTH],
        )
        .unwrap()
    }

    /// A member's bounds are refused only when the first time is after the
    /// last; equal endpoints are a valid single-instant interval.
    #[test]
    fn bounds_refuse_an_inverted_interval_and_accept_a_single_instant() {
        assert!(matches!(
            Bounds::new(5, 4),
            Err(RollSetError::InvalidBounds { first: 5, last: 4 })
        ));
        assert_eq!(Bounds::new(5, 5).unwrap().first(), 5);
    }

    /// A member with no record is refused; a member with one record is accepted.
    #[test]
    fn a_member_must_record_at_least_one_record() {
        let bounds = Bounds::new(1, 2).unwrap();
        let identity = MemberIdentity::new("unit").unwrap();
        assert!(matches!(
            RollSetMember::new(identity.clone(), 0, bounds, bounds, 0, [0; DIGEST_LENGTH]),
            Err(RollSetError::NoRecords)
        ));
        assert_eq!(
            RollSetMember::new(identity, 0, bounds, bounds, 1, [0; DIGEST_LENGTH])
                .unwrap()
                .records()
                .get(),
            1
        );
    }

    /// An empty identity is refused; a one-byte identity is accepted.
    #[test]
    fn an_identity_must_be_nonempty() {
        assert!(matches!(
            MemberIdentity::new(""),
            Err(RollSetError::EmptyIdentity)
        ));
        assert_eq!(MemberIdentity::new("x").unwrap().as_str(), "x");
    }

    /// Members written and read back come out in append order, with every field intact.
    #[test]
    fn members_round_trip_in_append_order() {
        let first = member("alpha", 1, (10, 20), (9, 19));
        let second = member("beta", 2, (21, 30), (21, 30));
        let mut writer = RollSetWriter::new(Vec::new(), &[]);
        writer.append(&first).unwrap();
        writer.append(&second).unwrap();
        let bytes = writer.into_inner();
        assert_eq!(read_members(&bytes).unwrap(), [first, second]);
    }

    /// A member whose identity is already recorded is refused before any byte is
    /// written, so the catalogue keeps exactly the members it had.
    #[test]
    fn a_duplicate_identity_is_refused_and_writes_nothing() {
        let original = member("alpha", 1, (10, 20), (9, 19));
        let mut writer = RollSetWriter::new(Vec::new(), std::slice::from_ref(&original));
        assert!(matches!(
            writer.append(&member("alpha", 2, (30, 40), (30, 40))),
            Err(RollSetError::Duplicate(_))
        ));
        assert!(writer.into_inner().is_empty());
    }

    /// A catalogue ending inside its final record is an explicit truncation at
    /// that record, whether the cut falls inside its payload or its length prefix.
    #[test]
    fn a_truncated_final_record_is_reported_not_dropped() {
        let mut writer = RollSetWriter::new(Vec::new(), &[]);
        writer
            .append(&member("alpha", 1, (10, 20), (9, 19)))
            .unwrap();
        let first_end = writer.into_inner().len();
        let mut writer = RollSetWriter::new(Vec::new(), &[]);
        writer
            .append(&member("alpha", 1, (10, 20), (9, 19)))
            .unwrap();
        writer
            .append(&member("beta", 2, (21, 30), (21, 30)))
            .unwrap();
        let bytes = writer.into_inner();
        assert!(matches!(
            read_members(&bytes[..bytes.len() - 1]),
            Err(RollSetError::Truncated { offset }) if offset == first_end
        ));
        assert!(matches!(
            read_members(&bytes[..first_end + 2]),
            Err(RollSetError::Truncated { offset }) if offset == first_end
        ));
        assert_eq!(read_members(&bytes[..first_end]).unwrap().len(), 1);
    }

    /// A query selects every member whose bounds share a time with it, including
    /// a member that ends exactly where the query starts, and nothing beyond.
    #[test]
    fn selection_includes_equal_endpoints_and_both_bounds_are_independent() {
        let members = [
            member("early", 1, (1, 5), (1, 2)),
            member("late", 2, (6, 9), (8, 9)),
        ];
        let query = Bounds::new(5, 5).unwrap();
        let by_receipt: Vec<_> = select_by_receipt(&members, query)
            .map(|m| m.identity().as_str())
            .collect();
        assert_eq!(by_receipt, ["early"]);
        let by_events: Vec<_> = select_by_events(&members, query).collect();
        assert!(by_events.is_empty());
    }
}
