// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The R11 admission of a registry three `summary` frame (P5 §4.5).
//!
//! A `summary` states bounds over an interval of the ordinary frames of its
//! segment. This module judges the content record and the decoded payload by
//! their local grammar and values and holds the interval order of a segment.
//! Comparing a claim with the rows it covers is a separate step that this
//! module does not take.
//!
//! The one function [`check`] is called, on the same bytes, by the whole read
//! and by the forward read, and by the writer on the payload it has encoded.
//! Each violation is a [`WireError`] whose reason is `out_of_range` for a
//! bound, `wrong_length` for a count or a length, `unordered_or_repeated` for
//! an order, `unregistered_value` for a code no registry holds and
//! `forbidden_combination` for an inconsistent pair of fields. The offset is
//! that of the first offending value: in the frame for the content record and
//! in the decoded payload for the payload.

mod compare;
mod evidence;
mod filter;
mod source_compare;
mod source_index;
mod string_index;
mod unit_filter;

use core::num::NonZeroU64;

use purrdf_xsd::datatype::{XSD_BOOLEAN, XSD_DATE_TIME, XSD_INTEGER, XSD_NON_NEGATIVE_INTEGER};

use super::fields::Fields;
use super::working::Working;
use super::{MalformedReason, REGISTRY_VERSION, WireError};

pub use compare::SummaryClaim;
pub(super) use compare::{
    ComparedSummary, Fact, Occurrence, Store, UnitClaim, Units, compare,
    compare_string_index_frame, compare_summary_frame,
};
pub(super) use evidence::authorize_prefixes;
pub(super) use evidence::{EvidenceEntries, MembershipPayload};
pub use evidence::{SummaryEvidence, SummaryPlan, SummarySelection, SummaryTest, select_summaries};
pub use filter::{MembershipFilter, TermKey, TermKeyForm};
pub(in crate::v2) use source_compare::reads_earlier_payloads;
#[cfg(test)]
pub(super) use source_compare::suppression_key;
pub(super) use source_compare::{
    AdjacencyKey, Mark, ParentCapture, ParentDefinition, Source, SourceKey, StatementKey,
    admit_typed_range, claim as source_claim, compare_source_index_with_parents,
    component_source_key, definition_source_key, external_term_digests, ordered_key,
    probe_suppression_key, reference_source, retain_bindings, retain_suppressions,
    retain_term_marks, source_locations, term_marks, typed_source_key,
};
pub use source_compare::{binding_referent_key, binding_term_key, blob_declaration_key};
pub(super) use source_index::{check as check_source_index, head_length, head_length_wide};
pub(super) use string_index::check as check_string_index;
pub use unit_filter::{UnitFilter, UnitFilterError, unit_keys};
pub(super) use unit_filter::{literal_probe_work, payload_holds_unit};

/// The most decoded payload bytes a summary can have, CBOR overhead included.
pub(super) const PAYLOAD_LIMIT: usize = 65536;
/// The fewest and most bits of a membership filter.
pub(super) const BITS: (u64, u64) = (8, 524_288);
/// The fewest and most positions one term sets in a membership filter.
pub(super) const HASHES: (u64, u64) = (1, 8);
/// The greatest `summary_kind` registry version three assigns.
const KINDS: u64 = 2;
/// The greatest `summary_law` registry version three assigns.
const LAWS: u64 = 2;
/// The greatest `value_kind` registry version three assigns.
const VALUE_KINDS: u64 = 5;
/// The instants `0001-01-01T00:00:00Z` through `9999-12-31T23:59:59Z`.
const SECONDS: (i128, i128) = (-62_135_596_800, 253_402_300_799);
/// The nanoseconds of a second are below this value.
const NANOSECONDS: u64 = 1_000_000_000;

/// The `summary_kind` of a value range.
pub(super) const VALUE_RANGE: u64 = 1;
/// The `summary_kind` of a membership filter.
pub(super) const MEMBERSHIP: u64 = 2;

/// The datatype IRI that P3 §1.5 generates for a kind of typed value, for the
/// kinds a value range admits.
pub(super) const fn datatype(kind: u64) -> Option<&'static str> {
    match kind {
        1 => Some(XSD_BOOLEAN),
        2 => Some(XSD_NON_NEGATIVE_INTEGER),
        3 => Some(XSD_INTEGER),
        4 => Some(XSD_DATE_TIME),
        _ => None,
    }
}

/// What a segment's summary, string index and source index frames have
/// admitted so far.
///
/// Summary intervals are admitted in file order and are disjoint and
/// increasing, so the end of the last admitted one is all a reader keeps; the
/// other two keep the last order and the end of each family.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Intervals {
    end: u64,
    /// The last admitted `string_index` in segment order.
    string_order: Option<string_index::Order>,
    /// The exclusive end of the last admitted `source_index` of each family.
    source_ends: [u64; 6],
}

impl Intervals {
    pub(super) const fn summary_window(&self, position: u64) -> std::ops::Range<u64> {
        self.end..position
    }
}

fn error(reason: MalformedReason, offset: usize) -> Working {
    WireError::new(reason, offset).into()
}

/// Judge a `summary` frame at ordinary position `position` of its segment.
///
/// `content` is the content record, `payload` the verified decoded payload
/// and `intervals` the intervals admitted before this frame. The interval is
/// admitted into `intervals` only when every check has passed, so a refused
/// summary leaves the order of the later ones unchanged.
///
/// # Errors
/// Returns the first violation: the interval of the content record, the
/// decoded length, then the payload in the order of its bytes. A code that a
/// later registry assigns is [`Working::Later`].
pub(super) fn check(
    content: Fields<'_>,
    payload: &[u8],
    position: u64,
    registry: NonZeroU64,
    intervals: &mut Intervals,
) -> Result<(), Working> {
    let end = check_header(content, payload.len(), intervals.summary_window(position))?;
    entries(payload, registry)?;
    intervals.end = end;
    Ok(())
}

/// P5-23a checks the interval and the decoded length before any entry.
pub(super) fn check_header(
    mut content: Fields<'_>,
    length: usize,
    window: std::ops::Range<u64>,
) -> Result<u64, Working> {
    content.record(2)?;
    let at_first = content.offset();
    let first = content.uint()?;
    let at_count = content.offset();
    let count = content.uint()?;
    content.finish()?;
    // Compare by subtraction: `first + count` can exceed the range of a `u64`.
    if count == 0 {
        return Err(error(MalformedReason::OutOfRange, at_count));
    }
    let Some(room) = window.end.checked_sub(first) else {
        return Err(error(MalformedReason::OutOfRange, at_first));
    };
    if count > room {
        return Err(error(MalformedReason::OutOfRange, at_count));
    }
    if first < window.start {
        return Err(error(MalformedReason::UnorderedOrRepeated, at_first));
    }
    if length > PAYLOAD_LIMIT {
        return Err(error(MalformedReason::OutOfRange, 0));
    }
    Ok(first + count)
}

/// The interval of a `summary` content record.
pub(in crate::v2) fn interval(mut content: Fields<'_>) -> Option<(u64, u64)> {
    content.record(2).ok()?;
    let first = content.uint().ok()?;
    let count = content.uint().ok()?;
    Some((first, count))
}

pub(in crate::v2) fn entries(payload: &[u8], registry: NonZeroU64) -> Result<Entries<'_>, Working> {
    let mut fields = Fields::new(payload);
    let at = fields.offset();
    let count = fields.array()?;
    if !(1..=2).contains(&count) {
        return Err(error(MalformedReason::WrongLength, at));
    }
    let mut previous = 0;
    let mut parsed = Entries::default();
    for _ in 0..count {
        let at = fields.offset();
        let length = fields.array()?;
        let known = registry.get() <= REGISTRY_VERSION;
        if length == 0 || (known && length != 3) {
            return Err(error(MalformedReason::WrongLength, at));
        }
        let at_kind = fields.offset();
        let kind = fields.uint()?;
        code(kind, KINDS, at_kind, registry)?;
        if kind <= previous {
            return Err(error(MalformedReason::UnorderedOrRepeated, at_kind));
        }
        previous = kind;
        if length != 3 {
            return Err(error(MalformedReason::WrongLength, at));
        }
        let at_law = fields.offset();
        let law = fields.uint()?;
        code(law, LAWS, at_law, registry)?;
        if kind == VALUE_RANGE {
            parsed.range = Some(value_range(&mut fields, registry, law)?);
        } else {
            parsed.membership = Some(membership(&mut fields, law)?);
        }
    }
    fields.finish()?;
    Ok(parsed)
}

/// Judge an enumeration code against the greatest the registry assigns: zero
/// and a code no registry holds are unregistered, and a code above the
/// assignments of a segment of a later registry is left to that registry.
fn code(value: u64, greatest: u64, at: usize, registry: NonZeroU64) -> Result<(), Working> {
    if value == 0 {
        Err(error(MalformedReason::UnregisteredValue, at))
    } else if value <= greatest {
        Ok(())
    } else if registry.get() > REGISTRY_VERSION {
        Err(Working::Later(at))
    } else {
        Err(error(MalformedReason::UnregisteredValue, at))
    }
}

/// One endpoint of a value range, with the offset of its record.
#[derive(Clone, Copy, Debug)]
struct Endpoint {
    value: Typed,
    at: usize,
}

/// A typed value of a kind a range compares: false precedes true, numbers
/// compare numerically and times by seconds then nanoseconds.
#[derive(Clone, Copy, Debug, Eq, PartialEq, PartialOrd)]
pub(in crate::v2) enum Typed {
    Boolean(bool),
    Unsigned(u64),
    Integer(i128),
    Time(i128, u64),
    Octets,
}

impl Typed {
    /// The `value_kind` code.
    pub(in crate::v2) const fn kind(self) -> u64 {
        match self {
            Self::Boolean(_) => 1,
            Self::Unsigned(_) => 2,
            Self::Integer(_) => 3,
            Self::Time(..) => 4,
            Self::Octets => 5,
        }
    }

    /// The typed value of an inline `literal_value` definition.
    pub(in crate::v2) fn of(value: super::TypedValue<'_>) -> Self {
        use super::TypedValue;
        match value {
            TypedValue::Boolean(value) => Self::Boolean(value),
            TypedValue::Unsigned(value) => Self::Unsigned(value),
            TypedValue::Integer(value) => Self::Integer(value),
            TypedValue::Time {
                seconds,
                nanoseconds,
            } => Self::Time(i128::from(seconds), u64::from(nanoseconds)),
            TypedValue::Octets(_) => Self::Octets,
        }
    }
}

/// The `value_range` entry of a payload.
#[derive(Clone, Copy, Debug)]
pub(in crate::v2) struct RangeEntry {
    pub(in crate::v2) law: u64,
    pub(in crate::v2) predicate: u64,
    pub(in crate::v2) kind: u64,
    pub(in crate::v2) min: Typed,
    pub(in crate::v2) max: Typed,
}

/// The `membership` entry of a payload.
#[derive(Clone, Copy, Debug)]
pub(in crate::v2) struct MembershipEntry<'a> {
    pub(in crate::v2) law: u64,
    pub(in crate::v2) bits: u64,
    pub(in crate::v2) hashes: u64,
    pub(in crate::v2) seed: [u8; 8],
    pub(in crate::v2) filter: &'a [u8],
}

/// The entries of a payload that [`check`] admits.
#[derive(Clone, Copy, Debug, Default)]
pub(in crate::v2) struct Entries<'a> {
    pub(in crate::v2) range: Option<RangeEntry>,
    pub(in crate::v2) membership: Option<MembershipEntry<'a>>,
}

fn value_range(
    fields: &mut Fields<'_>,
    registry: NonZeroU64,
    law: u64,
) -> Result<RangeEntry, Working> {
    fields.record(4)?;
    let predicate = fields.uint()?;
    let at_datatype = fields.offset();
    let text = fields.text()?;
    let low = endpoint(fields, registry)?;
    let high = endpoint(fields, registry)?;
    if low.value.kind() == 5 {
        return Err(error(MalformedReason::ForbiddenCombination, low.at));
    }
    if high.value.kind() != low.value.kind() {
        return Err(error(MalformedReason::ForbiddenCombination, high.at));
    }
    if datatype(low.value.kind()) != Some(text) {
        return Err(error(MalformedReason::ForbiddenCombination, at_datatype));
    }
    // The two endpoints are of one kind, so they compare.
    if high.value < low.value {
        return Err(error(MalformedReason::OutOfRange, high.at));
    }
    Ok(RangeEntry {
        law,
        predicate,
        kind: low.value.kind(),
        min: low.value,
        max: high.value,
    })
}

/// A `typed_value` (P3 §1.5): its tag is its `value_kind`.
fn endpoint(fields: &mut Fields<'_>, registry: NonZeroU64) -> Result<Endpoint, Working> {
    let at = fields.offset();
    let length = fields.array()?;
    if length == 0 {
        return Err(error(MalformedReason::WrongLength, at));
    }
    let at_kind = fields.offset();
    let kind = fields.uint()?;
    code(kind, VALUE_KINDS, at_kind, registry)?;
    if length != if kind == 4 { 3 } else { 2 } {
        return Err(error(MalformedReason::WrongLength, at));
    }
    let value = match kind {
        1 => Typed::Boolean(fields.boolean()?),
        2 => Typed::Unsigned(fields.uint()?),
        3 => Typed::Integer(fields.int()?),
        4 => {
            let at_seconds = fields.offset();
            let seconds = fields.int()?;
            if !(SECONDS.0..=SECONDS.1).contains(&seconds) {
                return Err(error(MalformedReason::OutOfRange, at_seconds));
            }
            let at_nanoseconds = fields.offset();
            let nanoseconds = fields.uint()?;
            if nanoseconds >= NANOSECONDS {
                return Err(error(MalformedReason::OutOfRange, at_nanoseconds));
            }
            Typed::Time(seconds, nanoseconds)
        }
        _ => {
            fields.bytes()?;
            Typed::Octets
        }
    };
    Ok(Endpoint { value, at })
}

fn membership<'a>(fields: &mut Fields<'a>, law: u64) -> Result<MembershipEntry<'a>, Working> {
    fields.record(4)?;
    let at_bits = fields.offset();
    let bits = fields.uint()?;
    if !(BITS.0..=BITS.1).contains(&bits) || bits % 8 != 0 {
        return Err(error(MalformedReason::OutOfRange, at_bits));
    }
    let at_hashes = fields.offset();
    let hashes = fields.uint()?;
    if !(HASHES.0..=HASHES.1).contains(&hashes) {
        return Err(error(MalformedReason::OutOfRange, at_hashes));
    }
    // The lengths are judged at the head of each byte string, so a filter
    // that claims more than `bits / 8` bytes is refused before it is read.
    let seed = fields.fixed_bytes::<8>()?;
    let filter = fields.bytes_with_length(bits / 8, MalformedReason::WrongLength)?;
    Ok(MembershipEntry {
        law,
        bits,
        hashes,
        seed: *seed,
        filter,
    })
}

#[cfg(test)]
mod tests {
    use purrdf_lex::cbor::head::{self, ARRAY, UNSIGNED};

    use super::*;

    const THREE: NonZeroU64 = NonZeroU64::MIN.saturating_add(2);
    const FOUR: NonZeroU64 = NonZeroU64::MIN.saturating_add(3);

    fn put(out: &mut Vec<u8>, major: u8, argument: u64) {
        head::push_head(out, major, argument);
    }

    /// A value range entry of law `law` over the two `uint` endpoints.
    fn range_entry(law: u64, datatype: &str, endpoint: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        put(&mut out, ARRAY, 3);
        put(&mut out, UNSIGNED, VALUE_RANGE);
        put(&mut out, UNSIGNED, law);
        put(&mut out, ARRAY, 4);
        put(&mut out, UNSIGNED, 1);
        head::write_text(&mut out, datatype).unwrap();
        out.extend_from_slice(endpoint);
        out.extend_from_slice(endpoint);
        out
    }

    fn unsigned_range() -> Vec<u8> {
        range_entry(1, XSD_NON_NEGATIVE_INTEGER, &[0x82, 2, 7])
    }

    fn membership_entry(seed: usize, filter: usize) -> Vec<u8> {
        let mut out = Vec::new();
        put(&mut out, ARRAY, 3);
        put(&mut out, UNSIGNED, MEMBERSHIP);
        put(&mut out, UNSIGNED, 1);
        put(&mut out, ARRAY, 4);
        put(&mut out, UNSIGNED, 16);
        put(&mut out, UNSIGNED, 2);
        head::write_bytes(&mut out, &vec![0; seed]).unwrap();
        head::write_bytes(&mut out, &vec![0; filter]).unwrap();
        out
    }

    fn list(entries: &[Vec<u8>]) -> Vec<u8> {
        let mut out = Vec::new();
        put(&mut out, ARRAY, entries.len() as u64);
        for entry in entries {
            out.extend_from_slice(entry);
        }
        out
    }

    /// Admit a payload as the summary at position 1 over frame 0.
    fn admit(payload: &[u8], registry: NonZeroU64) -> Result<(), MalformedReason> {
        let mut intervals = Intervals::default();
        check(
            Fields::new(&[0x82, 0, 1]),
            payload,
            1,
            registry,
            &mut intervals,
        )
        .map_err(|failure| match failure {
            Working::Malformed(error) => error.reason,
            Working::Later(_) => MalformedReason::UnregisteredValue,
        })
    }

    fn later(payload: &[u8]) -> bool {
        let mut intervals = Intervals::default();
        matches!(
            check(Fields::new(&[0x82, 0, 1]), payload, 1, FOUR, &mut intervals),
            Err(Working::Later(_))
        )
    }

    /// Protects P5-23a: one or two entries in strictly increasing kind order,
    /// the whole payload one array with nothing after it.
    #[test]
    fn entries_are_counted_and_in_increasing_kind_order() {
        let (range, filter) = (unsigned_range(), membership_entry(8, 2));
        assert_eq!(admit(&list(std::slice::from_ref(&range)), THREE), Ok(()));
        assert_eq!(
            admit(&list(&[range.clone(), filter.clone()]), THREE),
            Ok(())
        );
        assert_eq!(admit(&list(&[]), THREE), Err(MalformedReason::WrongLength));
        assert_eq!(
            admit(
                &list(&[range.clone(), filter.clone(), range.clone()]),
                THREE
            ),
            Err(MalformedReason::WrongLength)
        );
        assert_eq!(
            admit(&list(&[filter, range.clone()]), THREE),
            Err(MalformedReason::UnorderedOrRepeated)
        );
        assert_eq!(
            admit(&list(&[range.clone(), range.clone()]), THREE),
            Err(MalformedReason::UnorderedOrRepeated)
        );
        let mut trailing = list(&[range]);
        trailing.push(0);
        assert_eq!(admit(&trailing, THREE), Err(MalformedReason::WrongLength));
    }

    /// Protects P2 §7 and P2-63: a kind or a law of no registry is
    /// unregistered at registry three, and a code above the assignments in a
    /// segment of a later registry leaves the frame to that registry.
    #[test]
    fn a_kind_or_law_no_registry_holds_is_unregistered() {
        let law = |law| list(&[range_entry(law, XSD_NON_NEGATIVE_INTEGER, &[0x82, 2, 7])]);
        assert_eq!(admit(&law(2), THREE), Ok(()));
        for unassigned in [0, 3] {
            assert_eq!(
                admit(&law(unassigned), THREE),
                Err(MalformedReason::UnregisteredValue)
            );
        }
        assert!(!later(&law(2)));
        assert!(later(&law(3)));
        let mut kind = unsigned_range();
        kind[1] = 3;
        assert_eq!(
            admit(&list(&[kind.clone()]), THREE),
            Err(MalformedReason::UnregisteredValue)
        );
        assert!(later(&list(&[kind])));
        // The following item cannot supply a missing kind to an empty entry.
        let empty_entry = [0x82, 0x80, 3];
        for registry in [THREE, FOUR] {
            assert_eq!(
                admit(&empty_entry, registry),
                Err(MalformedReason::WrongLength)
            );
        }

        let mut short = unsigned_range();
        short[0] = 0x82;
        assert_eq!(
            admit(&list(&[short]), THREE),
            Err(MalformedReason::WrongLength)
        );
    }

    /// Protects P5-23a item 1: the datatype is the IRI P3 generates for the
    /// kind of the endpoints, and an octet endpoint is excluded.
    #[test]
    fn the_datatype_is_the_one_generated_for_the_endpoint_kind() {
        let uint = [0x82, 2, 7];
        let entry = |datatype, endpoint: &[u8]| list(&[range_entry(1, datatype, endpoint)]);
        assert_eq!(
            admit(&entry(XSD_NON_NEGATIVE_INTEGER, &uint), THREE),
            Ok(())
        );
        assert_eq!(
            admit(&entry(XSD_INTEGER, &uint), THREE),
            Err(MalformedReason::ForbiddenCombination)
        );
        assert_eq!(admit(&entry(XSD_INTEGER, &[0x82, 3, 7]), THREE), Ok(()));
        assert_eq!(
            admit(
                &entry(
                    "http://www.w3.org/2001/XMLSchema#hexBinary",
                    &[0x82, 5, 0x41, 7]
                ),
                THREE
            ),
            Err(MalformedReason::ForbiddenCombination)
        );
        assert_eq!(
            admit(&entry(XSD_NON_NEGATIVE_INTEGER, &[0x82, 6, 7]), THREE),
            Err(MalformedReason::UnregisteredValue)
        );
    }

    /// Protects P5-23a item 2: the seed has eight bytes and the filter
    /// `bits / 8`, judged before the bytes are read.
    #[test]
    fn the_seed_and_filter_lengths_follow_the_bit_count() {
        assert_eq!(admit(&list(&[membership_entry(8, 2)]), THREE), Ok(()));
        for (seed, filter) in [(7, 2), (9, 2), (8, 1), (8, 3)] {
            assert_eq!(
                admit(&list(&[membership_entry(seed, filter)]), THREE),
                Err(MalformedReason::WrongLength),
                "{seed} {filter}"
            );
        }
    }

    /// Protects P5-23a: the start of the interval is held against the end of
    /// the last admitted interval, and only a summary that passes moves it.
    #[test]
    fn a_refused_summary_does_not_move_the_interval_end() {
        let payload = list(&[unsigned_range()]);
        let at = |first: u8, count: u8, position, intervals: &mut Intervals| {
            check(
                Fields::new(&[0x82, first, count]),
                &payload,
                position,
                THREE,
                intervals,
            )
            .map_err(|failure| match failure {
                Working::Malformed(error) => error.reason,
                Working::Later(_) => MalformedReason::UnregisteredValue,
            })
        };
        let mut intervals = Intervals::default();
        assert_eq!(at(0, 2, 5, &mut intervals), Ok(()));
        assert_eq!(
            at(1, 1, 5, &mut intervals),
            Err(MalformedReason::UnorderedOrRepeated)
        );
        assert_eq!(at(2, 1, 5, &mut intervals), Ok(()));
        assert_eq!(
            at(2, 1, 5, &mut intervals),
            Err(MalformedReason::UnorderedOrRepeated)
        );
        let bad = list(&[]);
        assert!(check(Fields::new(&[0x82, 4, 1]), &bad, 5, THREE, &mut intervals).is_err());
        assert_eq!(at(3, 1, 5, &mut intervals), Ok(()));
    }
}
