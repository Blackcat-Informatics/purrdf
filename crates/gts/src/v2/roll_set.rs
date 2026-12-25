// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! PF-rollset catalogues for sealed GTS members.
//!
//! The catalogue is a generation two GTS file with profile 7. Receipt bounds
//! order the members, and caller-supplied predicates can carry event bounds.
//! Whole reads check the catalogue's own RDF; the separate holder procedure
//! compares member identities against files the caller supplies.

use std::fmt;
use std::num::NonZeroU64;

use super::{DIGEST_LENGTH, Line, RdfFold, ReadCapacity, ReadError, ReadGraph, Term, TermId, read};
use crate::wire::blake3_256;
use crate::{FastMap, FastSet};
use purrdf_lex::allocation::try_boxed;
use purrdf_xsd::XsdDatatype;
use purrdf_xsd::numeric::parse_integer_typed;
use purrdf_xsd::temporal::{days_from_civil, parse_datetime, parse_datetime_stamp};

mod catalogue;
mod holder;
pub use catalogue::{
    AuthoredBinding, Catalogue, CatalogueBinding, CatalogueError, CatalogueMember,
    CatalogueSettings, CatalogueWriter, SealedMember, read_catalogue, rebuild_catalogue,
};
pub use holder::{
    CatalogueTimes, HolderRefusal, MemberAgreement, MemberInput, MemberObservation, OrderFinding,
    OrderObservation, Reconciliation, select_by_events, select_by_receipt,
};

/// Why a catalogue value, record or write is refused.
#[derive(Debug)]
#[non_exhaustive]
pub enum RollSetError {
    /// The member identity is not an absolute IRI.
    InvalidIdentity,
    /// The allocator refused application metadata storage.
    Resource(std::collections::TryReserveError),
    /// The interval starts after it ends.
    InvalidBounds {
        /// The supplied first time.
        first: u64,
        /// The supplied last time.
        last: u64,
    },
    /// The member records no event: a sealed unit holds at least one record.
    NoRecords,
    /// A page predicate is empty: the vocabulary is the caller's and has no default.
    EmptyPredicate(PageField),
    /// A page predicate is already assigned to another field.
    ReusedPredicate(PageField),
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
    const fn labels(self) -> PageFieldLabels {
        let (code, name) = match self {
            Self::ReceiptFrom => ("receipt-from", "receipt start"),
            Self::ReceiptTo => ("receipt-to", "receipt end"),
            Self::EventFrom => ("event-from", "event start"),
            Self::EventTo => ("event-to", "event end"),
            Self::Records => ("records", "record count"),
        };
        PageFieldLabels { code, name }
    }
}

struct PageFieldLabels {
    code: &'static str,
    name: &'static str,
}

impl fmt::Display for RollSetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidIdentity => f.write_str("a member identity must be an absolute IRI"),
            Self::Resource(error) => error.fmt(f),
            Self::InvalidBounds { first, last } => {
                write!(f, "the interval starts at {first} after it ends at {last}")
            }
            Self::NoRecords => f.write_str("the member records no event"),
            Self::EmptyPredicate(field) => {
                write!(
                    f,
                    "the predicate for the page {} is empty",
                    field.labels().name
                )
            }
            Self::ReusedPredicate(field) => {
                write!(
                    f,
                    "the predicate for the page {} is already assigned",
                    field.labels().name
                )
            }
            Self::ZeroTick => f.write_str("a tick of zero nanoseconds measures no time"),
            Self::Read(error) => write!(f, "the sealed unit does not read completely: {error}"),
            Self::NotSecondGeneration => f.write_str("the sealed unit is not a generation 2 file"),
            Self::NoPages => f.write_str("the sealed unit carries no page"),
            Self::MissingPageField { page, field } => {
                write!(f, "the page {page} states no {}", field.labels().name)
            }
            Self::RepeatedPageField { page, field } => {
                write!(
                    f,
                    "the page {page} states its {} more than once",
                    field.labels().name
                )
            }
            Self::MalformedPageField { page, field } => {
                write!(
                    f,
                    "the {} of the page {page} is not a usable value",
                    field.labels().name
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
            Self::Resource(error) => Some(error),
            Self::Read(error) => Some(&**error),
            _ => None,
        }
    }
}

impl thin_rust_error::StructuredError for RollSetError {
    thin_rust_error::error_visit! {
        InvalidIdentity => "gts-roll-set-invalid-identity" {},
        Resource(cause) => "gts-roll-set-resource" { "cause" => Cause(cause) },
        InvalidBounds { first, last } => "gts-roll-set-invalid-bounds" {
            "first" => Unsigned(u128::from(*first)), "last" => Unsigned(u128::from(*last)),
        },
        NoRecords => "gts-roll-set-no-records" {},
        EmptyPredicate(field) => "gts-roll-set-empty-predicate" { "field" => Code(field.labels().code) },
        ReusedPredicate(field) => "gts-roll-set-reused-predicate" { "field" => Code(field.labels().code) },
        ZeroTick => "gts-roll-set-zero-tick" {},
        Read(cause) => "gts-roll-set-read" { "cause" => Cause(cause.as_ref()) },
        NotSecondGeneration => "gts-roll-set-generation" {},
        NoPages => "gts-roll-set-no-pages" {},
        MissingPageField { page, field } => "gts-roll-set-missing-page-field" {
            "page" => Text(page), "field" => Code(field.labels().code),
        },
        RepeatedPageField { page, field } => "gts-roll-set-repeated-page-field" {
            "page" => Text(page), "field" => Code(field.labels().code),
        },
        MalformedPageField { page, field } => "gts-roll-set-malformed-page-field" {
            "page" => Text(page), "field" => Code(field.labels().code),
        },
        PartialEventBounds { page } => "gts-roll-set-partial-event-bounds" { "page" => Text(page) },
        RecordCountOverflow => "gts-roll-set-record-count-overflow" {},
    }
}

fn boxed_read_error<E>(
    error: ReadError,
    read: impl FnOnce(Box<ReadError>) -> E,
    resource: impl FnOnce(std::collections::TryReserveError) -> E,
) -> E {
    try_boxed(error).map_or_else(resource, read)
}

/// The stable identity of a member of a roll set.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct MemberIdentity(Box<str>);

impl MemberIdentity {
    /// Names a member with its absolute IRI.
    /// # Errors
    /// Returns an error for an invalid IRI or refused allocation.
    pub fn new(name: &str) -> Result<Self, RollSetError> {
        if !matches!(purrdf_iri::is_absolute(name), Ok(true)) {
            return Err(RollSetError::InvalidIdentity);
        }
        let mut owned = String::new();
        owned
            .try_reserve_exact(name.len())
            .map_err(RollSetError::Resource)?;
        owned.push_str(name);
        Ok(Self(owned.into_boxed_str()))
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
    /// Returns an error for an empty or reused predicate or a zero tick.
    pub fn new(
        receipt_from: &str,
        receipt_to: &str,
        records: &str,
        tick_nanoseconds: u64,
    ) -> Result<Self, RollSetError> {
        let tick_nanoseconds = NonZeroU64::new(tick_nanoseconds).ok_or(RollSetError::ZeroTick)?;
        validate_page_predicates(&[
            (receipt_from, PageField::ReceiptFrom),
            (receipt_to, PageField::ReceiptTo),
            (records, PageField::Records),
        ])?;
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
    /// Returns an error for an empty or reused predicate.
    pub fn with_events(mut self, from: &str, to: &str) -> Result<Self, RollSetError> {
        validate_page_predicates(&[
            (&self.receipt_from, PageField::ReceiptFrom),
            (&self.receipt_to, PageField::ReceiptTo),
            (&self.records, PageField::Records),
            (from, PageField::EventFrom),
            (to, PageField::EventTo),
        ])?;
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

fn validate_page_predicates(fields: &[(&str, PageField)]) -> Result<(), RollSetError> {
    for (index, &(predicate, field)) in fields.iter().enumerate() {
        if predicate.is_empty() {
            return Err(RollSetError::EmptyPredicate(field));
        }
        if fields[..index].iter().any(|&(name, _)| name == predicate) {
            return Err(RollSetError::ReusedPredicate(field));
        }
    }
    Ok(())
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
    let read_error = |error| boxed_read_error(error, RollSetError::Read, RollSetError::Resource);
    let ReadGraph::Second(graph) = read(unit, capacity).map_err(read_error)? else {
        return Err(RollSetError::NotSecondGeneration);
    };
    let rdf = graph.into_complete_rdf().map_err(read_error)?;
    summarize_fold(&rdf, vocabulary, blake3_256(unit))
}

fn summarize_fold(
    rdf: &RdfFold,
    vocabulary: &PageVocabulary,
    digest: [u8; DIGEST_LENGTH],
) -> Result<UnitSummary, RollSetError> {
    let pages = collect_pages(rdf, vocabulary)?;
    if pages.is_empty() {
        return Err(RollSetError::NoPages);
    }
    let mut records: u64 = 0;
    let mut receipt: Option<(u64, u64)> = None;
    let mut events: Option<(u64, u64)> = None;
    let mut with_events = 0_usize;
    for (subject, fields) in &pages {
        let name = || page_name(rdf, *subject);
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
        digest,
    })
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
    let mut starts = FastSet::default();
    for line in rdf.lines() {
        let Line::Quad([subject, predicate, _], _) = line else {
            continue;
        };
        let Some(Term::Iri(predicate)) = rdf.term(predicate) else {
            continue;
        };
        if vocabulary.field_of(predicate) == Some(PageField::ReceiptFrom)
            && !starts.contains(&subject)
        {
            starts.try_reserve(1).map_err(RollSetError::Resource)?;
            starts.insert(subject);
        }
    }
    let mut index: FastMap<TermId, usize> = FastMap::default();
    let mut pages: Vec<(TermId, PageFields)> = Vec::new();
    for line in rdf.lines() {
        let Line::Quad([subject, predicate, object], _) = line else {
            continue;
        };
        if !starts.contains(&subject) {
            continue;
        }
        let Some(Term::Iri(predicate)) = rdf.term(predicate) else {
            continue;
        };
        let Some(field) = vocabulary.field_of(predicate) else {
            continue;
        };
        let at = if let Some(&at) = index.get(&subject) {
            at
        } else {
            index.try_reserve(1).map_err(RollSetError::Resource)?;
            let at = pages.len();
            crate::v2::fields::push(&mut pages, (subject, PageFields::default()))
                .map_err(RollSetError::Resource)?;
            index.insert(subject, at);
            at
        };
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
        assert!(matches!(
            MemberIdentity::new("unit"),
            Err(RollSetError::InvalidIdentity)
        ));
        let identity = MemberIdentity::new("urn:example:unit").unwrap();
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

    const VOCAB: &str = "urn:sparrow:vocab:";
    const MILLISECOND: u64 = 1_000_000;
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
        let unit = unit_of(&base_pages());
        let summary = summarize(&unit, true).unwrap();
        assert_eq!(summary.records().get(), 4);
        assert_eq!(summary.receipt(), Bounds::new(7, 9).unwrap());
        assert_eq!(summary.events(), Some(Bounds::new(5, 9).unwrap()));
        assert_eq!(summary.digest(), &blake3_256(&unit));
        let member = summary.into_member(MemberIdentity::new("urn:example:unit-a").unwrap(), 3);
        assert_eq!(member.ordinal(), 3);
        assert_eq!(member.events(), Some(Bounds::new(5, 9).unwrap()));
    }

    /// A caller may omit event predicates, or the unit may carry only receipt bounds.
    #[test]
    fn a_unit_without_event_bounds_has_a_receipt_summary() {
        let live = summarize(&unit_of(&[page((1, 2), None, 5)]), true).unwrap();
        assert_eq!(live.records().get(), 5);
        assert_eq!(live.receipt(), Bounds::new(1, 2).unwrap());
        assert_eq!(live.events(), None);
        assert_eq!(
            summarize(&unit_of(&base_pages()), false).unwrap().events(),
            None
        );
    }

    /// Compaction to canonical form with a closing index keeps the pages, so
    /// the recomputed bounds and count match the live segment's.
    #[test]
    fn a_compacted_unit_summarises_like_its_live_segment() {
        use crate::v2::{CompactionOutcome, compact};
        use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};

        let unit = unit_of(&base_pages());
        let live = summarize(&unit, true).unwrap();
        let ReadGraph::Second(graph) = read(&unit, ReadCapacity::default()).unwrap() else {
            panic!("expected a generation 2 unit");
        };
        let report = compact(
            &graph,
            None,
            Limit::new(0),
            &mut LabellingCapacity::new(u64::MAX, u64::MAX),
            Vec::new(),
        )
        .unwrap();
        let CompactionOutcome::Written(bytes) = report.outcome else {
            panic!("a complete page fold can be compacted");
        };
        let compacted = summarize(&bytes, true).unwrap();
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
            summarize_unit(&unit_of(&base_pages()), &other, ReadCapacity::default()),
            Err(RollSetError::NoPages)
        ));
        assert!(summarize(&unit_of(&base_pages()), true).is_ok());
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
                &unit_of(&base_pages()),
                &coarse(2 * MILLISECOND),
                ReadCapacity::default()
            ),
            Err(RollSetError::MalformedPageField {
                field: PageField::ReceiptFrom,
                ..
            })
        ));
        let micros = summarize_unit(
            &unit_of(&base_pages()),
            &coarse(1_000),
            ReadCapacity::default(),
        )
        .unwrap();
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
        let query = Bounds::new(5, 6).unwrap();
        assert!(summary.receipt().overlaps(Bounds::new(8, 8).unwrap()));
        let whole = summarize(&unit_of(&base_pages()), true).unwrap();
        assert_eq!(whole.events(), Some(Bounds::new(5, 9).unwrap()));
        assert!(whole.events().unwrap().overlaps(query));
    }

    /// A truncated unit does not read, and a first generation file is not a
    /// second generation unit; the intact second generation unit summarises.
    #[test]
    fn a_unit_must_read_as_a_complete_second_generation_file() {
        let bytes = unit_of(&base_pages());
        assert!(matches!(
            summarize(&bytes[..bytes.len() / 2], true),
            Err(RollSetError::Read(_))
        ));
        let first_generation = crate::writer::Writer::new("example").into_bytes();
        assert!(matches!(
            summarize(&first_generation, true),
            Err(RollSetError::NotSecondGeneration)
        ));
        assert!(summarize(&unit_of(&base_pages()), true).is_ok());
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
