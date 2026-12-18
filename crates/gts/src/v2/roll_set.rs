// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The roll-set catalogue: one record per sealed member of a roll set.
//!
//! A catalogue is an append-only sequence of records. Each record is a `u32`
//! little-endian payload length followed by the payload: the identity as a `u16`
//! length and its UTF-8 bytes, then the ordinal, the receipt bounds, a presence
//! byte with the event bounds (zero words when absent), the record count and the
//! digest of the sealed unit, with every integer little-endian. The reader
//! returns the members in append order. A final record that ends early is not an
//! error: the members before it are kept and its offset is reported by
//! [`ReadCatalogue::torn_tail`]. A caller that appends to such a catalogue
//! truncates it to that offset first.
//!
//! A member's catalogue entry is recomputed from the sealed unit itself with
//! [`summarize_unit`]: the bounds and the record count are the minimum, maximum
//! and sum over the pages the unit carries, read through the predicates a caller
//! names in a [`PageVocabulary`]. No stored catalogue is consulted.

use std::collections::BTreeSet;
use std::fmt;
use std::io::{self, Write};
use std::num::NonZeroU64;

use super::{DIGEST_LENGTH, Line, RdfFold, ReadCapacity, ReadError, ReadGraph, Term, TermId, read};
use crate::FastMap;
use crate::wire::blake3_256;
use purrdf_xsd::XsdDatatype;
use purrdf_xsd::numeric::parse_integer_typed;
use purrdf_xsd::temporal::{days_from_civil, parse_datetime, parse_datetime_stamp};

/// Bytes of the length prefix that opens every record.
const PREFIX_BYTES: usize = 4;
/// Bytes of the identity length field inside a record.
const IDENTITY_LENGTH_BYTES: usize = 2;
/// Bytes of the fixed fields that follow the identity inside a record: the
/// ordinal, the receipt bounds, the event presence byte, the event bounds (zero
/// when absent), the record count and the digest.
const FIXED_BYTES: usize = 8 * 6 + 1 + DIGEST_LENGTH;
/// The fewest bytes a record payload holds: a one-byte identity and the fixed fields.
const MIN_PAYLOAD: usize = IDENTITY_LENGTH_BYTES + 1 + FIXED_BYTES;
/// The most bytes a record payload holds: the longest identity and the fixed fields.
const MAX_PAYLOAD: usize = IDENTITY_LENGTH_BYTES + (u16::MAX as usize) + FIXED_BYTES;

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
    /// The record that starts at `offset` does not follow the record grammar.
    Malformed {
        /// Byte offset of the malformed record.
        offset: usize,
    },
    /// The sink refused a write or a flush.
    Io(io::Error),
    /// An earlier append failed, so the sink may hold part of a record and the
    /// writer refuses every further append.
    WriterFailed,
    /// A page predicate is empty: the vocabulary is the caller's and has no default.
    EmptyPredicate(PageField),
    /// The tick length is zero nanoseconds.
    ZeroTick,
    /// The sealed unit does not read as a complete generation 2 graph.
    Read(Box<ReadError>),
    /// The sealed unit is not a generation 2 file.
    NotSecondGeneration,
    /// No subject of the unit carries the receipt-start predicate: the unit has no page.
    NoPages,
    /// A page lacks a required field.
    MissingPageField {
        /// The page subject.
        page: Box<str>,
        /// The absent field.
        field: PageField,
    },
    /// A page states one field more than once.
    RepeatedPageField {
        /// The page subject.
        page: Box<str>,
        /// The repeated field.
        field: PageField,
    },
    /// A page field is not a value of the kind the field names, or does not fit.
    MalformedPageField {
        /// The page subject.
        page: Box<str>,
        /// The unreadable field.
        field: PageField,
    },
    /// A page states one event bound without the other.
    PartialEventBounds {
        /// The page subject.
        page: Box<str>,
    },
    /// The page record counts add up beyond `u64::MAX`.
    RecordCountOverflow,
}

/// A field of a page that the catalogue entry is computed from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PageField {
    /// The first receipt time of the page.
    ReceiptFrom,
    /// The last receipt time of the page.
    ReceiptTo,
    /// The first event time of the page.
    EventFrom,
    /// The last event time of the page.
    EventTo,
    /// The number of records in the page.
    Records,
}

impl PageField {
    const fn name(self) -> &'static str {
        match self {
            Self::ReceiptFrom => "receipt start",
            Self::ReceiptTo => "receipt end",
            Self::EventFrom => "event start",
            Self::EventTo => "event end",
            Self::Records => "record count",
        }
    }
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
            Self::Malformed { offset } => {
                write!(
                    f,
                    "the record at byte {offset} does not follow the catalogue grammar"
                )
            }
            Self::Io(error) => write!(f, "the catalogue sink refused a write: {error}"),
            Self::WriterFailed => f.write_str(
                "an earlier append failed and the sink may hold part of a record; the writer refuses further appends",
            ),
            Self::EmptyPredicate(field) => {
                write!(f, "the predicate for the page {} is empty", field.name())
            }
            Self::ZeroTick => f.write_str("a tick of zero nanoseconds measures no time"),
            Self::Read(error) => write!(f, "the sealed unit does not read completely: {error}"),
            Self::NotSecondGeneration => f.write_str("the sealed unit is not a generation 2 file"),
            Self::NoPages => f.write_str("the sealed unit carries no page"),
            Self::MissingPageField { page, field } => {
                write!(f, "the page {page} states no {}", field.name())
            }
            Self::RepeatedPageField { page, field } => {
                write!(
                    f,
                    "the page {page} states its {} more than once",
                    field.name()
                )
            }
            Self::MalformedPageField { page, field } => {
                write!(
                    f,
                    "the {} of the page {page} is not a usable value",
                    field.name()
                )
            }
            Self::PartialEventBounds { page } => {
                write!(
                    f,
                    "the page {page} states one event bound without the other"
                )
            }
            Self::RecordCountOverflow => f.write_str("the page record counts overflow"),
        }
    }
}

impl std::error::Error for RollSetError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Read(error) => Some(&**error),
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
    events: Option<Bounds>,
    records: NonZeroU64,
    digest: [u8; DIGEST_LENGTH],
}

impl RollSetMember {
    /// Records a sealed member. `events` is `None` when the sealed unit states no
    /// event times; such a member is selected by its receipt bounds only.
    ///
    /// # Errors
    /// Returns [`RollSetError::NoRecords`] when `records` is zero.
    pub fn new(
        identity: MemberIdentity,
        ordinal: u64,
        receipt: Bounds,
        events: Option<Bounds>,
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

    /// The first and last event times of the member, kept apart from its receipt
    /// bounds, or `None` when the sealed unit states no event times.
    #[must_use]
    pub const fn events(&self) -> Option<Bounds> {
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
        let (present, events) = self
            .events
            .map_or((0_u8, Bounds { first: 0, last: 0 }), |events| {
                (1_u8, events)
            });
        out.push(present);
        out.extend_from_slice(&events.first.to_le_bytes());
        out.extend_from_slice(&events.last.to_le_bytes());
        out.extend_from_slice(&self.records.get().to_le_bytes());
        out.extend_from_slice(&self.digest);
    }
}

/// Appends members to a catalogue, refusing a second member with the same identity.
#[derive(Debug)]
pub struct RollSetWriter<W: Write> {
    sink: W,
    identities: BTreeSet<MemberIdentity>,
    failed: bool,
}

impl<W: Write> RollSetWriter<W> {
    /// Starts appending to a catalogue whose members are `existing`, in the
    /// order they were read from it. The sink must already end on a record
    /// boundary: a catalogue read with a torn tail is truncated to its torn offset
    /// first.
    pub fn new(sink: W, existing: &[RollSetMember]) -> Self {
        Self {
            sink,
            identities: existing.iter().map(|m| m.identity.clone()).collect(),
            failed: false,
        }
    }

    /// Appends one member and flushes the sink. A refused member writes no bytes.
    ///
    /// # Errors
    /// Returns [`RollSetError::Duplicate`] when the identity is already recorded,
    /// [`RollSetError::Io`] when the sink refuses the write or the flush, and
    /// [`RollSetError::WriterFailed`] for every append after such a failure. The
    /// sink may then hold part of a record, so the caller recovers it with
    /// [`Self::into_inner`] and reconciles its contents before it creates another
    /// writer.
    pub fn append(&mut self, member: &RollSetMember) -> Result<(), RollSetError> {
        if self.failed {
            return Err(RollSetError::WriterFailed);
        }
        if self.identities.contains(&member.identity) {
            return Err(RollSetError::Duplicate(member.identity.clone()));
        }
        let mut bytes = Vec::new();
        member.encode(&mut bytes);
        let written = self.sink.write_all(&bytes).and_then(|()| self.sink.flush());
        if let Err(error) = written {
            self.failed = true;
            return Err(RollSetError::Io(error));
        }
        self.identities.insert(member.identity.clone());
        Ok(())
    }

    /// Returns the sink.
    pub fn into_inner(self) -> W {
        self.sink
    }
}

/// The members of a catalogue read in append order, and where its bytes stop
/// being a complete record.
#[derive(Clone, Debug, PartialEq, Eq)]
#[must_use]
pub struct ReadCatalogue {
    members: Vec<RollSetMember>,
    torn_tail: Option<usize>,
}

impl ReadCatalogue {
    /// The complete members, in append order.
    #[must_use]
    pub fn members(&self) -> &[RollSetMember] {
        &self.members
    }

    /// The byte offset of a final record that ends early, or `None` when the
    /// catalogue ends on a record boundary. The caller truncates the catalogue to
    /// this offset before it appends to it.
    #[must_use]
    pub const fn torn_tail(&self) -> Option<usize> {
        self.torn_tail
    }
}

/// Reads the complete members of a catalogue, in append order.
///
/// # Errors
/// Returns [`RollSetError::Malformed`] for a complete record outside the grammar
/// and [`RollSetError::Duplicate`] for a repeated identity. A final record that
/// ends early is not an error; it is reported by [`ReadCatalogue::torn_tail`].
pub fn read_members(bytes: &[u8]) -> Result<ReadCatalogue, RollSetError> {
    let mut members = Vec::new();
    let mut identities = BTreeSet::new();
    let mut offset = 0;
    while offset < bytes.len() {
        let rest = &bytes[offset..];
        let Some(prefix) = rest.get(..PREFIX_BYTES) else {
            return Ok(ReadCatalogue {
                members,
                torn_tail: Some(offset),
            });
        };
        // A complete prefix is written whole before any payload byte, so a torn
        // write cannot change it. A length no record can carry is corruption.
        let Ok(payload_len) = usize::try_from(u32::from_le_bytes([
            prefix[0], prefix[1], prefix[2], prefix[3],
        ])) else {
            return Err(RollSetError::Malformed { offset });
        };
        if !(MIN_PAYLOAD..=MAX_PAYLOAD).contains(&payload_len) {
            return Err(RollSetError::Malformed { offset });
        }
        let Some(payload) = rest.get(PREFIX_BYTES..PREFIX_BYTES + payload_len) else {
            return Ok(ReadCatalogue {
                members,
                torn_tail: Some(offset),
            });
        };
        let member = decode(payload).ok_or(RollSetError::Malformed { offset })?;
        if !identities.insert(member.identity.clone()) {
            return Err(RollSetError::Duplicate(member.identity));
        }
        members.push(member);
        offset += PREFIX_BYTES + payload.len();
    }
    Ok(ReadCatalogue {
        members,
        torn_tail: None,
    })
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
    // The presence byte at 24 selects the event bounds at 25 and 33. An absent
    // interval is written as zero words, so a record has one encoding.
    let events = match *fixed.get(24)? {
        0 => {
            if word(25)? != 0 || word(33)? != 0 {
                return None;
            }
            None
        }
        1 => Some(Bounds::new(word(25)?, word(33)?).ok()?),
        _ => return None,
    };
    let digest: [u8; DIGEST_LENGTH] = fixed.get(49..49 + DIGEST_LENGTH)?.try_into().ok()?;
    RollSetMember::new(identity, word(0)?, receipt, events, word(41)?, digest).ok()
}

/// The members whose receipt bounds overlap `query`, in the order given.
pub fn select_by_receipt(
    members: &[RollSetMember],
    query: Bounds,
) -> impl Iterator<Item = &RollSetMember> {
    members.iter().filter(move |m| m.receipt.overlaps(query))
}

/// The members whose event bounds overlap `query`, in the order given. A member
/// with no event bounds is never selected by this function.
pub fn select_by_events(
    members: &[RollSetMember],
    query: Bounds,
) -> impl Iterator<Item = &RollSetMember> {
    members
        .iter()
        .filter(move |m| m.events.is_some_and(|events| events.overlaps(query)))
}

/// The predicates and time unit that read page bounds out of a sealed unit.
///
/// The predicates are the caller's vocabulary: none is defaulted. A page is the
/// subject that states the receipt-start predicate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageVocabulary {
    receipt_from: Box<str>,
    receipt_to: Box<str>,
    records: Box<str>,
    events: Option<(Box<str>, Box<str>)>,
    tick_nanoseconds: NonZeroU64,
}

impl PageVocabulary {
    /// Names the predicates of the receipt bounds and the record count, and the
    /// length of one catalogue tick in nanoseconds (a millisecond catalogue
    /// passes `1_000_000`). The time objects are `xsd:dateTime` or
    /// `xsd:dateTimeStamp` literals with a timezone.
    ///
    /// # Errors
    /// Returns [`RollSetError::EmptyPredicate`] for an empty predicate and
    /// [`RollSetError::ZeroTick`] for a zero tick.
    pub fn new(
        receipt_from: &str,
        receipt_to: &str,
        records: &str,
        tick_nanoseconds: u64,
    ) -> Result<Self, RollSetError> {
        let tick_nanoseconds = NonZeroU64::new(tick_nanoseconds).ok_or(RollSetError::ZeroTick)?;
        for (predicate, field) in [
            (receipt_from, PageField::ReceiptFrom),
            (receipt_to, PageField::ReceiptTo),
            (records, PageField::Records),
        ] {
            if predicate.is_empty() {
                return Err(RollSetError::EmptyPredicate(field));
            }
        }
        Ok(Self {
            receipt_from: receipt_from.into(),
            receipt_to: receipt_to.into(),
            records: records.into(),
            events: None,
            tick_nanoseconds,
        })
    }

    /// Also reads event bounds through these predicates.
    ///
    /// # Errors
    /// Returns [`RollSetError::EmptyPredicate`] for an empty predicate.
    pub fn with_events(mut self, from: &str, to: &str) -> Result<Self, RollSetError> {
        for (predicate, field) in [(from, PageField::EventFrom), (to, PageField::EventTo)] {
            if predicate.is_empty() {
                return Err(RollSetError::EmptyPredicate(field));
            }
        }
        self.events = Some((from.into(), to.into()));
        Ok(self)
    }

    fn field_of(&self, predicate: &str) -> Option<PageField> {
        if predicate == &*self.receipt_from {
            return Some(PageField::ReceiptFrom);
        }
        if predicate == &*self.receipt_to {
            return Some(PageField::ReceiptTo);
        }
        if predicate == &*self.records {
            return Some(PageField::Records);
        }
        let (from, to) = self.events.as_ref()?;
        if predicate == &**from {
            Some(PageField::EventFrom)
        } else if predicate == &**to {
            Some(PageField::EventTo)
        } else {
            None
        }
    }
}

/// What a sealed unit's own pages say about it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnitSummary {
    records: NonZeroU64,
    receipt: Bounds,
    events: Option<Bounds>,
    digest: [u8; DIGEST_LENGTH],
}

impl UnitSummary {
    /// The number of records over all pages.
    #[must_use]
    pub const fn records(&self) -> NonZeroU64 {
        self.records
    }

    /// The least first and greatest last receipt time over the pages.
    #[must_use]
    pub const fn receipt(&self) -> Bounds {
        self.receipt
    }

    /// The least first and greatest last event time over the pages, when the
    /// vocabulary names event predicates and every page states them. A unit in
    /// which only some pages state event bounds has none.
    #[must_use]
    pub const fn events(&self) -> Option<Bounds> {
        self.events
    }

    /// The BLAKE3-256 digest of the sealed unit's bytes.
    #[must_use]
    pub const fn digest(&self) -> &[u8; DIGEST_LENGTH] {
        &self.digest
    }

    /// The catalogue member for this unit, at the identity and ordinal of the
    /// root the unit is found under. The member carries the event bounds the unit
    /// states, or none when it states none.
    #[must_use]
    pub fn into_member(self, identity: MemberIdentity, ordinal: u64) -> RollSetMember {
        RollSetMember {
            identity,
            ordinal,
            receipt: self.receipt,
            events: self.events,
            records: self.records,
            digest: self.digest,
        }
    }
}

#[derive(Default)]
struct PageFields {
    values: [Option<u64>; 5],
}

/// Recomputes a sealed unit's catalogue entry from its own pages.
///
/// A page's record count is a literal of an integer datatype, within that
/// datatype's range, and each time is an `xsd:dateTime` or `xsd:dateTimeStamp`
/// literal with a timezone; any other literal is an unusable page field. The
/// bounds are the minimum first and maximum last time over the pages, the record
/// count is the sum of the pages' counts, and the digest is the BLAKE3-256 digest
/// of `unit`.
///
/// # Errors
/// Returns [`RollSetError::Read`] when the unit does not read completely,
/// [`RollSetError::NotSecondGeneration`] for another generation,
/// [`RollSetError::NoPages`] when no subject states the receipt start, a
/// missing, repeated or unusable page field as the matching page error,
/// [`RollSetError::PartialEventBounds`] for a page that states one event bound
/// without the other, [`RollSetError::InvalidBounds`] when a page starts after it
/// ends, and [`RollSetError::RecordCountOverflow`] or [`RollSetError::NoRecords`]
/// for an unusable total.
///
/// When some pages state event bounds and others do not, no event interval
/// covers every record of the unit, so the summary claims none: its event bounds
/// are `None` and the member is selected by receipt only.
pub fn summarize_unit(
    unit: &[u8],
    vocabulary: &PageVocabulary,
    capacity: ReadCapacity,
) -> Result<UnitSummary, RollSetError> {
    let ReadGraph::Second(graph) =
        read(unit, capacity).map_err(|error| RollSetError::Read(Box::new(error)))?
    else {
        return Err(RollSetError::NotSecondGeneration);
    };
    let rdf = graph
        .into_complete_rdf()
        .map_err(|error| RollSetError::Read(Box::new(error)))?;
    let pages = collect_pages(&rdf, vocabulary)?;
    if pages.is_empty() {
        return Err(RollSetError::NoPages);
    }
    let mut records: u64 = 0;
    let mut receipt: Option<(u64, u64)> = None;
    let mut events: Option<(u64, u64)> = None;
    let mut with_events = 0_usize;
    for (subject, fields) in &pages {
        let name = || page_name(&rdf, *subject);
        let get = |field: PageField| fields.values[field as usize];
        let required = |field: PageField| {
            get(field).ok_or_else(|| RollSetError::MissingPageField {
                page: name(),
                field,
            })
        };
        records = records
            .checked_add(required(PageField::Records)?)
            .ok_or(RollSetError::RecordCountOverflow)?;
        let page = Bounds::new(
            required(PageField::ReceiptFrom)?,
            required(PageField::ReceiptTo)?,
        )?;
        receipt = Some(widen(receipt, page));
        if vocabulary.events.is_some() {
            match (get(PageField::EventFrom), get(PageField::EventTo)) {
                (Some(from), Some(to)) => {
                    events = Some(widen(events, Bounds::new(from, to)?));
                    with_events += 1;
                }
                (None, None) => {}
                _ => return Err(RollSetError::PartialEventBounds { page: name() }),
            }
        }
    }
    // Event bounds that only some pages state do not cover the unit's records.
    if with_events != pages.len() {
        events = None;
    }
    let receipt = receipt.ok_or(RollSetError::NoPages)?;
    Ok(UnitSummary {
        records: NonZeroU64::new(records).ok_or(RollSetError::NoRecords)?,
        receipt: Bounds::new(receipt.0, receipt.1)?,
        events: events.map(|(from, to)| Bounds {
            first: from,
            last: to,
        }),
        digest: blake3_256(unit),
    })
}

/// Rebuilds the catalogue members from the sealed units themselves, in the order
/// given. Each unit is a member identity, its ordinal and its bytes; every entry
/// is derived with [`summarize_unit`] and no stored catalogue is read.
///
/// # Errors
/// Returns the first error [`summarize_unit`] returns for a unit, and
/// [`RollSetError::Duplicate`] when two units carry the same identity. No member
/// is returned when any unit is refused.
pub fn rebuild_catalogue<'a>(
    units: impl IntoIterator<Item = (MemberIdentity, u64, &'a [u8])>,
    vocabulary: &PageVocabulary,
    capacity: ReadCapacity,
) -> Result<Vec<RollSetMember>, RollSetError> {
    let mut identities = BTreeSet::new();
    let mut members = Vec::new();
    for (identity, ordinal, unit) in units {
        if !identities.insert(identity.clone()) {
            return Err(RollSetError::Duplicate(identity));
        }
        members.push(summarize_unit(unit, vocabulary, capacity)?.into_member(identity, ordinal));
    }
    Ok(members)
}

fn widen(current: Option<(u64, u64)>, page: Bounds) -> (u64, u64) {
    current.map_or((page.first, page.last), |(first, last)| {
        (first.min(page.first), last.max(page.last))
    })
}

fn page_name(rdf: &RdfFold, subject: TermId) -> Box<str> {
    match rdf.term(subject) {
        Some(Term::Iri(text)) => text.as_ref().into(),
        _ => "(blank node)".into(),
    }
}

/// The pages of the fold in order of first occurrence, each with its fields.
fn collect_pages(
    rdf: &RdfFold,
    vocabulary: &PageVocabulary,
) -> Result<Vec<(TermId, PageFields)>, RollSetError> {
    // A page is a subject that states the receipt-start predicate. Only those
    // subjects are validated, so a non-page never fails the summary.
    let mut starts: FastMap<TermId, ()> = FastMap::default();
    for line in rdf.lines() {
        let Line::Quad([subject, predicate, _], _) = line else {
            continue;
        };
        let Some(Term::Iri(predicate)) = rdf.term(predicate) else {
            continue;
        };
        if vocabulary.field_of(predicate) == Some(PageField::ReceiptFrom) {
            starts.insert(subject, ());
        }
    }
    let mut index: FastMap<TermId, usize> = FastMap::default();
    let mut pages: Vec<(TermId, PageFields)> = Vec::new();
    for line in rdf.lines() {
        let Line::Quad([subject, predicate, object], _) = line else {
            continue;
        };
        if !starts.contains_key(&subject) {
            continue;
        }
        let Some(Term::Iri(predicate)) = rdf.term(predicate) else {
            continue;
        };
        let Some(field) = vocabulary.field_of(predicate) else {
            continue;
        };
        let at = *index.entry(subject).or_insert_with(|| {
            pages.push((subject, PageFields::default()));
            pages.len() - 1
        });
        let malformed = || RollSetError::MalformedPageField {
            page: page_name(rdf, subject),
            field,
        };
        let Some(Term::Typed { lexical, datatype }) = rdf.term(object) else {
            return Err(malformed());
        };
        let value = page_value(rdf, lexical, *datatype, field, vocabulary.tick_nanoseconds)
            .ok_or_else(malformed)?;
        let slot = &mut pages[at].1.values[field as usize];
        if slot.replace(value).is_some() {
            return Err(RollSetError::RepeatedPageField {
                page: page_name(rdf, subject),
                field,
            });
        }
    }
    Ok(pages)
}

/// The value a page literal states for `field`, or `None` when its datatype does
/// not suit the field or its lexical form is not a value of that datatype in range.
fn page_value(
    rdf: &RdfFold,
    lexical: &str,
    datatype: TermId,
    field: PageField,
    tick: NonZeroU64,
) -> Option<u64> {
    let Some(Term::Iri(iri)) = rdf.term(datatype) else {
        return None;
    };
    let datatype = XsdDatatype::from_iri(iri)?;
    if field == PageField::Records {
        if !datatype.is_integer_family() {
            return None;
        }
        let count = parse_integer_typed(lexical, datatype).ok()?;
        return u64::try_from(i128::try_from(&count).ok()?).ok();
    }
    ticks(lexical, datatype, tick)
}

/// Whole ticks since the Unix epoch of an `xsd:dateTime` or `xsd:dateTimeStamp`
/// literal, or `None` for another datatype, a lexical form outside its space, a
/// value with no timezone, an instant before the epoch or between two ticks, or
/// a count beyond `u64`.
fn ticks(lexical: &str, datatype: XsdDatatype, tick: NonZeroU64) -> Option<u64> {
    let value = match datatype {
        XsdDatatype::DateTime => parse_datetime(lexical),
        XsdDatatype::DateTimeStamp => parse_datetime_stamp(lexical),
        _ => return None,
    }
    .ok()?;
    let offset = i128::from(value.timezone_minutes()?);
    // The seconds field is canonical decimal text; it holds at most nanoseconds.
    let seconds = value.second().canonical_lexical();
    let (whole, fraction) = seconds.split_once('.').unwrap_or((&seconds, ""));
    if fraction.len() > 9 {
        return None;
    }
    let fraction = format!("{fraction:0<9}");
    let second_nanos = i128::from(whole.parse::<u32>().ok()?)
        .checked_mul(NANOS_PER_SECOND)?
        .checked_add(i128::from(fraction.parse::<u32>().ok()?))?;
    let nanos = days_from_civil(value.year(), value.month(), value.day())
        .checked_mul(86_400 * NANOS_PER_SECOND)?
        .checked_add(i128::from(value.hour()) * 3_600 * NANOS_PER_SECOND)?
        .checked_add(i128::from(value.minute()) * 60 * NANOS_PER_SECOND)?
        .checked_add(second_nanos)?
        .checked_sub(offset * 60 * NANOS_PER_SECOND)?;
    let nanos = u128::try_from(nanos).ok()?;
    let tick = u128::from(tick.get());
    if nanos % tick != 0 {
        return None;
    }
    u64::try_from(nanos / tick).ok()
}

const NANOS_PER_SECOND: i128 = 1_000_000_000;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v2::rdf_segment_bytes;
    use purrdf_xsd::datatype::{
        XSD_BYTE, XSD_DATE_TIME, XSD_DATE_TIME_STAMP, XSD_HEX_BINARY, XSD_INTEGER,
        XSD_POSITIVE_INTEGER, XSD_STRING, XSD_UNSIGNED_LONG,
    };

    fn member(name: &str, ordinal: u64, receipt: (u64, u64), events: (u64, u64)) -> RollSetMember {
        RollSetMember::new(
            MemberIdentity::new(name).unwrap(),
            ordinal,
            Bounds::new(receipt.0, receipt.1).unwrap(),
            Some(Bounds::new(events.0, events.1).unwrap()),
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
            RollSetMember::new(
                identity.clone(),
                0,
                bounds,
                Some(bounds),
                0,
                [0; DIGEST_LENGTH]
            ),
            Err(RollSetError::NoRecords)
        ));
        assert_eq!(
            RollSetMember::new(identity, 0, bounds, Some(bounds), 1, [0; DIGEST_LENGTH])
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

    /// An identity of more than `u16::MAX` bytes is refused; one of exactly
    /// `u16::MAX` bytes is accepted.
    #[test]
    fn an_identity_longer_than_a_record_holds_is_refused() {
        let longest = usize::from(u16::MAX);
        assert!(matches!(
            MemberIdentity::new(&"i".repeat(longest + 1)),
            Err(RollSetError::IdentityTooLong { bytes }) if bytes == longest + 1
        ));
        assert_eq!(
            MemberIdentity::new(&"i".repeat(longest))
                .unwrap()
                .as_str()
                .len(),
            longest
        );
    }

    /// Members written and read back come out in append order, with every field
    /// intact, including a member that states no event bounds.
    #[test]
    fn members_round_trip_in_append_order() {
        let first = member("alpha", 1, (10, 20), (9, 19));
        let second = member("beta", 2, (21, 30), (21, 30));
        let receipt_only = RollSetMember::new(
            MemberIdentity::new("gamma").unwrap(),
            3,
            Bounds::new(31, 40).unwrap(),
            None,
            2,
            [3; DIGEST_LENGTH],
        )
        .unwrap();
        let mut writer = RollSetWriter::new(Vec::new(), &[]);
        writer.append(&first).unwrap();
        writer.append(&second).unwrap();
        writer.append(&receipt_only).unwrap();
        let bytes = writer.into_inner();
        let read = read_members(&bytes).unwrap();
        assert_eq!(read.members(), [first, second, receipt_only]);
        assert_eq!(read.torn_tail(), None);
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
        assert_eq!(writer.into_inner(), Vec::<u8>::new());
    }

    /// A sink that fails its flush after the bytes of a record reached it.
    struct FlushFailsOnce {
        bytes: Vec<u8>,
        pending: bool,
    }

    impl Write for FlushFailsOnce {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.bytes.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            if std::mem::take(&mut self.pending) {
                Err(io::Error::other("flush refused"))
            } else {
                Ok(())
            }
        }
    }

    /// A failed flush leaves the record in the sink, so the writer refuses every
    /// later append rather than writing the same identity again. A sound writer
    /// beside it still appends once and still rejects the duplicate.
    #[test]
    fn a_failed_flush_poisons_its_writer_and_a_sound_writer_still_appends() {
        let first = member("alpha", 1, (10, 20), (9, 19));
        let mut failing = RollSetWriter::new(
            FlushFailsOnce {
                bytes: Vec::new(),
                pending: true,
            },
            &[],
        );
        assert!(matches!(failing.append(&first), Err(RollSetError::Io(_))));
        assert!(matches!(
            failing.append(&first),
            Err(RollSetError::WriterFailed)
        ));
        assert!(matches!(
            failing.append(&member("beta", 2, (21, 30), (21, 30))),
            Err(RollSetError::WriterFailed)
        ));
        let mut expected = Vec::new();
        first.encode(&mut expected);
        assert_eq!(failing.into_inner().bytes, expected);

        let mut sound = RollSetWriter::new(Vec::new(), &[]);
        sound.append(&first).unwrap();
        assert!(matches!(
            sound.append(&first),
            Err(RollSetError::Duplicate(_))
        ));
        assert_eq!(sound.into_inner(), expected);
    }

    /// A catalogue ending inside its final record keeps the complete members before
    /// it and reports the torn record's offset, whether the cut falls inside its
    /// payload or its length prefix. A cut on a record boundary reports no tear.
    #[test]
    fn a_torn_final_record_keeps_the_members_before_it() {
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
        for cut in [bytes.len() - 1, first_end + 2] {
            let read = read_members(&bytes[..cut]).unwrap();
            assert_eq!(read.members().len(), 1);
            assert_eq!(read.torn_tail(), Some(first_end));
        }
        let boundary = read_members(&bytes[..first_end]).unwrap();
        assert_eq!(boundary.members().len(), 1);
        assert_eq!(boundary.torn_tail(), None);
    }

    /// A length prefix no record can carry is corruption and is refused, even when
    /// fewer bytes follow it than the prefix names. A plausible prefix whose payload
    /// is cut short is a torn tail beside it.
    #[test]
    fn an_impossible_length_prefix_is_malformed_and_a_short_payload_is_torn() {
        let mut writer = RollSetWriter::new(Vec::new(), &[]);
        writer
            .append(&member("alpha", 1, (10, 20), (9, 19)))
            .unwrap();
        let valid = writer.into_inner();
        let mut impossible = valid.clone();
        impossible.extend_from_slice(&1_u32.to_le_bytes());
        impossible.push(0);
        assert!(matches!(
            read_members(&impossible),
            Err(RollSetError::Malformed { offset }) if offset == valid.len()
        ));
        let mut short = valid.clone();
        short.extend_from_slice(&200_u32.to_le_bytes());
        short.push(0);
        let read = read_members(&short).unwrap();
        assert_eq!(read.members().len(), 1);
        assert_eq!(read.torn_tail(), Some(valid.len()));
    }

    /// The prefix bounds are exact. A prefix one above `MAX_PAYLOAD` or one below
    /// `MIN_PAYLOAD` is malformed even with few bytes behind it; a prefix equal to
    /// either limit whose payload is cut short is a torn tail that keeps the
    /// members before it.
    #[test]
    fn the_length_prefix_bounds_are_exact() {
        let mut writer = RollSetWriter::new(Vec::new(), &[]);
        writer
            .append(&member("alpha", 1, (10, 20), (9, 19)))
            .unwrap();
        let valid = writer.into_inner();
        let with_prefix = |prefix: u32| {
            let mut bytes = valid.clone();
            bytes.extend_from_slice(&prefix.to_le_bytes());
            bytes.extend_from_slice(&[0; 3]);
            read_members(&bytes)
        };
        let max = u32::try_from(MAX_PAYLOAD).unwrap();
        let min = u32::try_from(MIN_PAYLOAD).unwrap();
        for impossible in [u32::MAX, max + 1, min - 1] {
            assert!(
                matches!(
                    with_prefix(impossible),
                    Err(RollSetError::Malformed { offset }) if offset == valid.len()
                ),
                "prefix {impossible}"
            );
        }
        for limit in [min, max] {
            let read = with_prefix(limit).unwrap();
            assert_eq!(read.members().len(), 1, "prefix {limit}");
            assert_eq!(read.torn_tail(), Some(valid.len()), "prefix {limit}");
        }
    }

    /// A record at each identity-length limit writes and reads back, and its
    /// encoded size is the limit the reader enforces.
    #[test]
    fn records_at_the_identity_length_limits_round_trip() {
        for (length, payload) in [(1, MIN_PAYLOAD), (usize::from(u16::MAX), MAX_PAYLOAD)] {
            let original = member(&"i".repeat(length), 1, (10, 20), (9, 19));
            let mut writer = RollSetWriter::new(Vec::new(), &[]);
            writer.append(&original).unwrap();
            let bytes = writer.into_inner();
            assert_eq!(bytes.len(), PREFIX_BYTES + payload);
            let read = read_members(&bytes).unwrap();
            assert_eq!(read.members(), std::slice::from_ref(&original));
            assert_eq!(read.torn_tail(), None);
        }
    }

    /// A complete record that breaks the record grammar is malformed, whichever
    /// field breaks it; the uncorrupted record beside them reads.
    #[test]
    fn a_complete_record_outside_the_grammar_is_malformed() {
        let mut writer = RollSetWriter::new(Vec::new(), &[]);
        writer
            .append(&member("alpha", 1, (10, 20), (9, 19)))
            .unwrap();
        let valid = writer.into_inner();
        assert_eq!(read_members(&valid).unwrap().members().len(), 1);
        let cases: [(&str, Corrupt); 5] = [
            ("identity is not UTF-8", |b| {
                b[PREFIX_BYTES + IDENTITY_LENGTH_BYTES] = 0xFF;
            }),
            ("identity length disagrees with the payload", |b| {
                b[PREFIX_BYTES] = 4;
            }),
            ("inverted receipt bounds", |b| {
                let at = PREFIX_BYTES + IDENTITY_LENGTH_BYTES + 5 + 8;
                b[at..at + 8].copy_from_slice(&21_u64.to_le_bytes());
            }),
            ("inverted event bounds", |b| {
                let at = PREFIX_BYTES + IDENTITY_LENGTH_BYTES + 5 + 8 * 3 + 1;
                b[at..at + 8].copy_from_slice(&20_u64.to_le_bytes());
            }),
            ("zero record count", |b| {
                let at = PREFIX_BYTES + IDENTITY_LENGTH_BYTES + 5 + 8 * 5 + 1;
                b[at..at + 8].copy_from_slice(&0_u64.to_le_bytes());
            }),
        ];
        for (name, corrupt) in cases {
            let mut bytes = valid.clone();
            corrupt(&mut bytes);
            assert!(
                matches!(
                    read_members(&bytes),
                    Err(RollSetError::Malformed { offset: 0 })
                ),
                "{name}"
            );
        }
    }

    /// The reader refuses a catalogue that repeats an identity, and reads the same
    /// two members when their identities differ.
    #[test]
    fn a_repeated_identity_is_refused_by_the_reader() {
        let mut first = RollSetWriter::new(Vec::new(), &[]);
        first
            .append(&member("alpha", 1, (10, 20), (9, 19)))
            .unwrap();
        let mut bytes = first.into_inner();
        let mut again = RollSetWriter::new(Vec::new(), &[]);
        again
            .append(&member("alpha", 2, (30, 40), (30, 40)))
            .unwrap();
        bytes.extend(again.into_inner());
        assert!(matches!(
            read_members(&bytes),
            Err(RollSetError::Duplicate(identity)) if identity.as_str() == "alpha"
        ));
        let mut two = RollSetWriter::new(Vec::new(), &[]);
        two.append(&member("alpha", 1, (10, 20), (9, 19))).unwrap();
        let mut beta = RollSetWriter::new(Vec::new(), &[]);
        beta.append(&member("beta", 2, (30, 40), (30, 40))).unwrap();
        let mut distinct = two.into_inner();
        distinct.extend(beta.into_inner());
        assert_eq!(read_members(&distinct).unwrap().members().len(), 2);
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
        assert!(select_by_events(&members, query).next().is_none());
    }

    const VOCAB: &str = "urn:sparrow:vocab:";
    const MILLISECOND: u64 = 1_000_000;
    const EVENT_UNIT: &[u8] =
        include_bytes!("../../tests/fixtures/v2/roll-set/segment-event-writer.gts");
    const LIVE_UNIT: &[u8] = include_bytes!("../../tests/fixtures/v2/roll-set/segment-writer.gts");
    const CANONICAL_UNIT: &[u8] =
        include_bytes!("../../tests/fixtures/v2/roll-set/segment-canonical.gts");

    fn vocabulary(with_events: bool) -> PageVocabulary {
        let name = |local: &str| format!("{VOCAB}{local}");
        let base = PageVocabulary::new(
            &name("receivedFrom"),
            &name("receivedTo"),
            &name("records"),
            MILLISECOND,
        )
        .unwrap();
        if with_events {
            base.with_events(&name("eventFrom"), &name("eventTo"))
                .unwrap()
        } else {
            base
        }
    }

    fn summarize(unit: &[u8], with_events: bool) -> Result<UnitSummary, RollSetError> {
        summarize_unit(unit, &vocabulary(with_events), ReadCapacity::default())
    }

    /// The unit with receipt and event bounds on both pages is summarised as the
    /// minimum and maximum over its pages, and the record count is their sum.
    #[test]
    fn a_unit_with_event_bounds_is_summarised_over_its_pages() {
        let summary = summarize(EVENT_UNIT, true).unwrap();
        assert_eq!(summary.records().get(), 4);
        assert_eq!(summary.receipt(), Bounds::new(7, 9).unwrap());
        assert_eq!(summary.events(), Some(Bounds::new(5, 9).unwrap()));
        assert_eq!(summary.digest(), &blake3_256(EVENT_UNIT));
        let member = summary.into_member(MemberIdentity::new("unit-a").unwrap(), 3);
        assert_eq!(member.ordinal(), 3);
        assert_eq!(member.events(), Some(Bounds::new(5, 9).unwrap()));
    }

    /// A unit whose pages carry no event bounds becomes a member with none. It
    /// round-trips through the catalogue, is selected by its receipt bounds, and is
    /// never selected by its event bounds. Naming no event predicates ignores the
    /// bounds a unit does carry.
    #[test]
    fn a_unit_without_event_bounds_is_a_member_selected_by_receipt_only() {
        let live = summarize(LIVE_UNIT, true).unwrap();
        assert_eq!(live.records().get(), 5);
        assert_eq!(live.receipt(), Bounds::new(1, 2).unwrap());
        assert_eq!(live.events(), None);
        let member = live.into_member(MemberIdentity::new("unit-b").unwrap(), 0);
        assert_eq!(member.events(), None);
        let mut writer = RollSetWriter::new(Vec::new(), &[]);
        writer.append(&member).unwrap();
        let bytes = writer.into_inner();
        let read = read_members(&bytes).unwrap();
        assert_eq!(read.members(), std::slice::from_ref(&member));
        let universe = Bounds::new(0, u64::MAX).unwrap();
        assert!(select_by_events(read.members(), universe).next().is_none());
        assert_eq!(select_by_receipt(read.members(), universe).count(), 1);
        assert_eq!(summarize(EVENT_UNIT, false).unwrap().events(), None);
    }

    /// The presence byte of an event interval is zero or one, and an absent
    /// interval is zero words. A record with any other presence byte, or with
    /// nonzero words under an absent interval, is malformed; the same member with
    /// its canonical encoding reads.
    #[test]
    fn an_absent_event_interval_has_one_encoding() {
        let receipt_only = RollSetMember::new(
            MemberIdentity::new("gamma").unwrap(),
            3,
            Bounds::new(31, 40).unwrap(),
            None,
            2,
            [3; DIGEST_LENGTH],
        )
        .unwrap();
        let mut writer = RollSetWriter::new(Vec::new(), &[]);
        writer.append(&receipt_only).unwrap();
        let bytes = writer.into_inner();
        assert_eq!(
            read_members(&bytes).unwrap().members(),
            std::slice::from_ref(&receipt_only)
        );
        let presence = PREFIX_BYTES + IDENTITY_LENGTH_BYTES + "gamma".len() + 8 + 16;
        let mut bad_presence = bytes.clone();
        bad_presence[presence] = 2;
        assert!(matches!(
            read_members(&bad_presence),
            Err(RollSetError::Malformed { offset: 0 })
        ));
        let mut nonzero_absent = bytes;
        nonzero_absent[presence + 1] = 1;
        assert!(matches!(
            read_members(&nonzero_absent),
            Err(RollSetError::Malformed { offset: 0 })
        ));
    }

    /// Compaction to canonical form with a closing index keeps the pages, so
    /// the recomputed bounds and count match the live segment's.
    #[test]
    fn a_compacted_unit_summarises_like_its_live_segment() {
        let live = summarize(LIVE_UNIT, true).unwrap();
        let compacted = summarize(CANONICAL_UNIT, true).unwrap();
        assert_eq!(compacted.records(), live.records());
        assert_eq!(compacted.receipt(), live.receipt());
        assert_eq!(compacted.events(), live.events());
    }

    /// A missing vocabulary, a unit that does not read and a unit whose pages
    /// lack a configured field are refused; the neighbouring valid input still
    /// summarises.
    #[test]
    fn invalid_inputs_are_refused_beside_a_valid_one() {
        assert!(matches!(
            PageVocabulary::new("", "b", "c", MILLISECOND),
            Err(RollSetError::EmptyPredicate(PageField::ReceiptFrom))
        ));
        assert!(matches!(
            PageVocabulary::new("a", "b", "c", 0),
            Err(RollSetError::ZeroTick)
        ));
        assert!(matches!(
            vocabulary(false).with_events("", "e"),
            Err(RollSetError::EmptyPredicate(PageField::EventFrom))
        ));
        let other = PageVocabulary::new(
            "urn:example:from",
            "urn:example:to",
            "urn:example:records",
            MILLISECOND,
        )
        .unwrap();
        assert!(matches!(
            summarize_unit(EVENT_UNIT, &other, ReadCapacity::default()),
            Err(RollSetError::NoPages)
        ));
        assert!(summarize(EVENT_UNIT, true).is_ok());
    }

    /// A time that falls between two ticks is refused rather than rounded; the
    /// same unit read at a tick that divides its times succeeds.
    #[test]
    fn a_time_between_ticks_is_refused_not_rounded() {
        let name = |local: &str| format!("{VOCAB}{local}");
        let coarse = |tick| {
            PageVocabulary::new(
                &name("receivedFrom"),
                &name("receivedTo"),
                &name("records"),
                tick,
            )
            .unwrap()
        };
        assert!(matches!(
            summarize_unit(
                EVENT_UNIT,
                &coarse(2 * MILLISECOND),
                ReadCapacity::default()
            ),
            Err(RollSetError::MalformedPageField {
                field: PageField::ReceiptFrom,
                ..
            })
        ));
        let micros = summarize_unit(EVENT_UNIT, &coarse(1_000), ReadCapacity::default()).unwrap();
        assert_eq!(micros.receipt(), Bounds::new(7_000, 9_000).unwrap());
    }

    /// The object of a page fact.
    #[derive(Clone)]
    enum Object {
        Time(u64),
        Count(String),
        /// A literal of a stated datatype, whatever the field.
        Literal(&'static str, &'static str),
        Iri(&'static str),
    }

    /// A change that breaks one field of an encoded record.
    type Corrupt = fn(&mut Vec<u8>);
    type Page = Vec<(&'static str, Object)>;
    /// The error a case must raise, or `None` when the unit must summarise.
    type Expect = Option<fn(&RollSetError) -> bool>;
    type PageCase = (&'static str, Vec<Page>, Expect);

    fn page(receipt: (u64, u64), events: Option<(u64, u64)>, records: u64) -> Page {
        let mut facts = vec![
            ("receivedFrom", Object::Time(receipt.0)),
            ("receivedTo", Object::Time(receipt.1)),
            ("records", Object::Count(records.to_string())),
        ];
        if let Some((from, to)) = events {
            facts.push(("eventFrom", Object::Time(from)));
            facts.push(("eventTo", Object::Time(to)));
        }
        facts
    }

    fn replace(page: &mut Page, predicate: &str, object: Object) {
        let fact = page
            .iter_mut()
            .find(|(name, _)| *name == predicate)
            .unwrap();
        fact.1 = object;
    }

    /// A sealed unit that states each page's facts, built through the segment writer.
    fn unit_of(pages: &[Page]) -> Vec<u8> {
        let mut fold = RdfFold::default();
        let date_time = fold.intern_term(Term::Iri(XSD_DATE_TIME.into())).unwrap();
        let integer = fold.intern_term(Term::Iri(XSD_INTEGER.into())).unwrap();
        for (at, facts) in pages.iter().enumerate() {
            let subject = fold
                .intern_term(Term::Iri(format!("urn:example:page:{at}").into()))
                .unwrap();
            for (local, object) in facts {
                let predicate = fold
                    .intern_term(Term::Iri(format!("{VOCAB}{local}").into()))
                    .unwrap();
                let object = match object {
                    Object::Time(ms) => fold
                        .intern_term(Term::Typed {
                            lexical: format!(
                                "1970-01-01T00:{:02}:{:02}.{:03}Z",
                                ms / 60_000,
                                ms / 1000 % 60,
                                ms % 1000
                            )
                            .into(),
                            datatype: date_time,
                        })
                        .unwrap(),
                    Object::Count(text) => fold
                        .intern_term(Term::Typed {
                            lexical: text.clone().into(),
                            datatype: integer,
                        })
                        .unwrap(),
                    Object::Literal(lexical, iri) => {
                        let datatype = fold.intern_term(Term::Iri((*iri).into())).unwrap();
                        fold.intern_term(Term::Typed {
                            lexical: (*lexical).into(),
                            datatype,
                        })
                        .unwrap()
                    }
                    Object::Iri(iri) => fold.intern_term(Term::Iri((*iri).into())).unwrap(),
                };
                fold.add_line(Line::Quad([subject, predicate, object], None))
                    .unwrap();
            }
        }
        rdf_segment_bytes(&fold).unwrap()
    }

    fn base_pages() -> Vec<Page> {
        vec![page((7, 8), Some((5, 6)), 2), page((8, 9), Some((6, 9)), 2)]
    }

    /// Each way a page can be unusable is refused as its own error, and the
    /// boundary beside it, which a valid unit can state, still summarises.
    #[test]
    fn page_refusals_are_specific_and_their_valid_neighbours_summarise() {
        let mut cases: Vec<PageCase> = Vec::new();
        let mut with = |name, edit: &dyn Fn(&mut Vec<Page>), expect: Expect| {
            let mut pages = base_pages();
            edit(&mut pages);
            cases.push((name, pages, expect));
        };
        with("the base unit", &|_| {}, None);
        with(
            "a page lacks its record count",
            &|p| p[1].retain(|(name, _)| *name != "records"),
            Some(|e| {
                matches!(
                    e,
                    RollSetError::MissingPageField {
                        field: PageField::Records,
                        ..
                    }
                )
            }),
        );
        with(
            "a page states its receipt end twice",
            &|p| p[0].push(("receivedTo", Object::Time(10))),
            Some(|e| {
                matches!(
                    e,
                    RollSetError::RepeatedPageField {
                        field: PageField::ReceiptTo,
                        ..
                    }
                )
            }),
        );
        with(
            "the record count is not a literal",
            &|p| replace(&mut p[0], "records", Object::Iri("urn:example:two")),
            Some(|e| {
                matches!(
                    e,
                    RollSetError::MalformedPageField {
                        field: PageField::Records,
                        ..
                    }
                )
            }),
        );
        with(
            "the record count does not parse",
            &|p| replace(&mut p[0], "records", Object::Count("two".into())),
            Some(|e| {
                matches!(
                    e,
                    RollSetError::MalformedPageField {
                        field: PageField::Records,
                        ..
                    }
                )
            }),
        );
        with(
            "the record count is a hexBinary literal",
            &|p| replace(&mut p[0], "records", Object::Literal("10", XSD_HEX_BINARY)),
            Some(|e| {
                matches!(
                    e,
                    RollSetError::MalformedPageField {
                        field: PageField::Records,
                        ..
                    }
                )
            }),
        );
        with(
            "the record count is an unsigned long literal",
            &|p| {
                replace(
                    &mut p[0],
                    "records",
                    Object::Literal("2", XSD_UNSIGNED_LONG),
                );
            },
            None,
        );
        with(
            "a receipt time is a string literal",
            &|p| {
                replace(
                    &mut p[0],
                    "receivedTo",
                    Object::Literal("1970-01-01T00:00:00.008Z", XSD_STRING),
                );
            },
            Some(|e| {
                matches!(
                    e,
                    RollSetError::MalformedPageField {
                        field: PageField::ReceiptTo,
                        ..
                    }
                )
            }),
        );
        with(
            "an event time is a dateTimeStamp literal",
            &|p| {
                replace(
                    &mut p[0],
                    "eventTo",
                    Object::Literal("1970-01-01T00:00:00.006Z", XSD_DATE_TIME_STAMP),
                );
            },
            None,
        );
        for (name, datatype, lexical, accepted) in [
            ("a byte count above its range", XSD_BYTE, "200", false),
            ("a byte count at its top", XSD_BYTE, "127", true),
            (
                "a zero positiveInteger count",
                XSD_POSITIVE_INTEGER,
                "0",
                false,
            ),
            (
                "a one positiveInteger count",
                XSD_POSITIVE_INTEGER,
                "1",
                true,
            ),
            ("a negative-zero integer count", XSD_INTEGER, "-0", true),
            ("a negative integer count", XSD_INTEGER, "-1", false),
        ] {
            let edit = move |p: &mut Vec<Page>| {
                replace(&mut p[0], "records", Object::Literal(lexical, datatype));
            };
            with(
                name,
                &edit,
                if accepted {
                    None
                } else {
                    Some(|e| {
                        matches!(
                            e,
                            RollSetError::MalformedPageField {
                                field: PageField::Records,
                                ..
                            }
                        )
                    })
                },
            );
        }
        with(
            "a page states one event bound",
            &|p| p[1].retain(|(name, _)| *name != "eventTo"),
            Some(|e| matches!(e, RollSetError::PartialEventBounds { .. })),
        );
        with(
            "the record counts overflow",
            &|p| {
                replace(&mut p[0], "records", Object::Count(u64::MAX.to_string()));
                replace(&mut p[1], "records", Object::Count("1".into()));
            },
            Some(|e| matches!(e, RollSetError::RecordCountOverflow)),
        );
        with(
            "the record counts reach u64::MAX",
            &|p| {
                replace(&mut p[0], "records", Object::Count(u64::MAX.to_string()));
                replace(&mut p[1], "records", Object::Count("0".into()));
            },
            None,
        );
        with(
            "a page receipt interval is inverted",
            &|p| replace(&mut p[0], "receivedFrom", Object::Time(9)),
            Some(|e| matches!(e, RollSetError::InvalidBounds { first: 9, last: 8 })),
        );
        with(
            "a page receipt interval is one instant",
            &|p| replace(&mut p[0], "receivedFrom", Object::Time(8)),
            None,
        );
        with(
            "a page event interval is inverted",
            &|p| replace(&mut p[1], "eventFrom", Object::Time(10)),
            Some(|e| matches!(e, RollSetError::InvalidBounds { first: 10, last: 9 })),
        );
        with(
            "the page counts sum to zero",
            &|p| {
                replace(&mut p[0], "records", Object::Count("0".into()));
                replace(&mut p[1], "records", Object::Count("0".into()));
            },
            Some(|e| matches!(e, RollSetError::NoRecords)),
        );
        with(
            "the page counts sum to one",
            &|p| {
                replace(&mut p[0], "records", Object::Count("0".into()));
                replace(&mut p[1], "records", Object::Count("1".into()));
            },
            None,
        );
        for (name, pages, expect) in cases {
            let result = summarize(&unit_of(&pages), true);
            match expect {
                None => assert!(result.is_ok(), "{name}: {result:?}"),
                Some(matches) => {
                    let error = result.expect_err(name);
                    assert!(matches(&error), "{name}: {error:?}");
                }
            }
        }
    }

    /// A unit whose pages disagree about event bounds states none: its receipt
    /// bounds and record count are those of every page, it is selected by receipt
    /// and never by events, and a unit in which every page states them is selected
    /// by both.
    #[test]
    fn a_unit_with_mixed_event_bounds_is_selected_by_receipt_only() {
        let mixed = vec![page((7, 8), Some((5, 6)), 2), page((8, 9), None, 2)];
        let summary = summarize(&unit_of(&mixed), true).unwrap();
        assert_eq!(summary.records().get(), 4);
        assert_eq!(summary.receipt(), Bounds::new(7, 9).unwrap());
        assert_eq!(summary.events(), None);
        let members = [summary.into_member(MemberIdentity::new("mixed").unwrap(), 0)];
        let query = Bounds::new(5, 6).unwrap();
        assert_eq!(
            select_by_receipt(&members, Bounds::new(8, 8).unwrap()).count(),
            1
        );
        assert_eq!(select_by_events(&members, query).count(), 0);
        let whole = summarize(&unit_of(&base_pages()), true).unwrap();
        assert_eq!(whole.events(), Some(Bounds::new(5, 9).unwrap()));
        let members = [whole.into_member(MemberIdentity::new("whole").unwrap(), 0)];
        assert_eq!(select_by_events(&members, query).count(), 1);
    }

    /// A truncated unit does not read, and a first generation file is not a
    /// second generation unit; the intact second generation unit summarises.
    #[test]
    fn a_unit_must_read_as_a_complete_second_generation_file() {
        assert!(matches!(
            summarize(&EVENT_UNIT[..EVENT_UNIT.len() / 2], true),
            Err(RollSetError::Read(_))
        ));
        let first_generation = crate::writer::Writer::new("example").into_bytes();
        assert!(matches!(
            summarize(&first_generation, true),
            Err(RollSetError::NotSecondGeneration)
        ));
        assert!(summarize(EVENT_UNIT, true).is_ok());
    }

    /// The rebuilt catalogue is derived from the sealed units alone: it equals the
    /// members built by hand from each unit's summary, in the order given, and a
    /// unit whose pages disagree about event bounds still rebuilds, with none.
    /// Two units under one identity are refused beside the distinct pair.
    #[test]
    fn a_rebuilt_catalogue_equals_the_members_summarised_by_hand() {
        let mixed = unit_of(&[page((7, 8), Some((5, 6)), 2), page((8, 9), None, 2)]);
        let name = |text: &str| MemberIdentity::new(text).unwrap();
        let units = [
            (name("event"), 0, EVENT_UNIT),
            (name("live"), 1, LIVE_UNIT),
            (name("canonical"), 2, CANONICAL_UNIT),
            (name("mixed"), 3, mixed.as_slice()),
        ];
        let by_hand: Vec<RollSetMember> = units
            .iter()
            .map(|(identity, ordinal, unit)| {
                summarize(unit, true)
                    .unwrap()
                    .into_member(identity.clone(), *ordinal)
            })
            .collect();
        let rebuilt =
            rebuild_catalogue(units.clone(), &vocabulary(true), ReadCapacity::default()).unwrap();
        assert_eq!(rebuilt, by_hand);
        assert_eq!(rebuilt[3].events(), None);
        assert_eq!(rebuilt[3].records().get(), 4);
        let repeated = [units[0].clone(), (name("event"), 1, LIVE_UNIT)];
        assert!(matches!(
            rebuild_catalogue(repeated, &vocabulary(true), ReadCapacity::default()),
            Err(RollSetError::Duplicate(identity)) if identity.as_str() == "event"
        ));
    }

    /// A time literal is read in the `xsd:dateTime` grammar and counted in whole
    /// ticks from the Unix epoch: it needs a timezone, which shifts it to UTC, and
    /// it must lie between the epoch and the largest count `u64` holds. Every
    /// refusal sits beside the neighbour that must still read.
    #[test]
    fn a_time_literal_must_be_an_xsd_instant_within_the_tick_range() {
        let nano = NonZeroU64::new(1).unwrap();
        let date_time = XsdDatatype::DateTime;
        for (lexical, datatype, expected) in [
            ("1970-01-01T00:00:00Z", date_time, Some(0)),
            ("1969-12-31T23:59:59.999999999Z", date_time, None),
            ("1970-01-01T00:00:00.007Z", date_time, Some(7_000_000)),
            ("1970-01-01T00:00:00.007", date_time, None),
            ("1970-01-01 00:00:00.007Z", date_time, None),
            ("1970-01-01t00:00:00.007z", date_time, None),
            ("1970-01-01T01:00:00.007+01:00", date_time, Some(7_000_000)),
            ("1970-01-01T23:59:60Z", date_time, None),
            ("1970-01-01T00:00:00.0000000001Z", date_time, None),
            ("2554-07-21T23:34:33.709551615Z", date_time, Some(u64::MAX)),
            ("2554-07-21T23:34:33.709551616Z", date_time, None),
            ("1970-01-01T00:00:00Z", XsdDatatype::DateTimeStamp, Some(0)),
            ("1970-01-01T00:00:00", XsdDatatype::DateTimeStamp, None),
            ("1970-01-01T00:00:00Z", XsdDatatype::String, None),
        ] {
            assert_eq!(ticks(lexical, datatype, nano), expected, "{lexical}");
        }
    }
}
