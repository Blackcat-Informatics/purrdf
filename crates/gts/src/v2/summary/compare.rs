// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The R19 comparison of an admitted `summary` against the clear row
//! occurrences it covers (P5-23b, P5-23c).
//!
//! The comparison reads the rows the reader retained for each covered
//! ordinary position, resolved against the segment's dictionary as it stood
//! when each row arrived, and the fold's term arena. It never reads input
//! again.

use core::num::NonZeroU64;
use core::ops::Range;
use std::collections::{TryReserveError, VecDeque};

use super::filter::{TermKey, TermKeyForm, annotation_digest, literal_digest, position_in};
use super::string_index::Order;
use super::{Entries, Intervals, MembershipEntry, RangeEntry, Typed};
use crate::FastMap;
use crate::v2::link::FrameClass;
use crate::v2::rdf::dictionary::{ByReferenceTerms, DictionaryPrefix};
use crate::v2::rdf::{
    Line, LiteralDirection, RdfFold, RowDisposition, RowScope, SegmentDictionary, Term, TermId,
};
use crate::v2::rows::{RowLayout, RowWalk};
use crate::v2::stored_reference::{ReferenceTargets, TargetLookup};
use crate::v2::{ContentError, DIGEST_LENGTH, FrameType, Row};

/// The outcome of one claim's comparison.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SummaryClaim {
    /// The covered occurrences agree with the claim.
    Verified,
    /// The comparison could not run or was inconclusive: no finding.
    Unverified,
    /// The covered occurrences contradict the claim.
    Contradicted,
}

/// What the reader knows of one ordinary frame of the segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::v2) struct Fact {
    /// The frame carries rows (types 2 through 5).
    pub(in crate::v2) rows: bool,
    /// The frame folded cleanly: linked or healed, verified, no failure.
    pub(in crate::v2) folded: bool,
    /// The frame is of a type that could contribute terms or rows and that
    /// the reader does not know, or is sealed.
    pub(in crate::v2) opaque_source: bool,
    /// The frame type, when the reader holds the frame and recognizes it.
    pub(in crate::v2) kind: Option<FrameType>,
}

impl Fact {
    /// A frame the reader holds nothing of.
    pub(in crate::v2) const UNKNOWN: Self = Self {
        rows: false,
        folded: false,
        opaque_source: true,
        kind: None,
    };

    pub(in crate::v2) fn of(kind: Option<FrameType>, unknown: bool, folded: bool) -> Self {
        Self {
            rows: matches!(
                kind,
                Some(
                    FrameType::Quads
                        | FrameType::ReifierBindings
                        | FrameType::Annotations
                        | FrameType::EmptyGraphs
                )
            ),
            folded,
            opaque_source: unknown || kind == Some(FrameType::Sealed),
            kind,
        }
    }
}

/// The retained comparison inputs of one segment, by ordinary position.
#[derive(Debug, Default)]
pub(in crate::v2) struct Store<'b> {
    /// The store of the frames before these, when this store continues a
    /// segment already read: its positions are the first ones.
    base: Option<&'b Self>,
    /// The facts of the frames from position `base.len()` on.
    facts: Vec<Fact>,
    /// Earliest summary position with a preceding unavailable source.
    first_opaque: Option<u64>,
    rows: FastMap<u64, (RetainedRows, RowScope)>,
    units: FastMap<u64, Units>,
    /// Forward occurrences need ranges; whole readers keep the smaller
    /// directory above and leave this map unallocated.
    forward_units: FastMap<u64, ForwardUnits>,
    /// The records of clear terms, bindings, suppression and blob frames.
    sources: FastMap<u64, super::source_compare::Source>,
    first_missing_terms: Option<u64>,
    /// The definitions that depend on a by-reference one, by identifier.
    tainted: FastMap<u64, super::source_compare::Taint>,
    /// Inline values by original definition, even when another definition
    /// maps to the same RDF term.
    inline: FastMap<u64, Typed>,
    /// Reused across the summaries of this segment.
    digests: DigestCache,
    /// The last string index compared by this forward store.
    retired_units: Option<Order>,
}

#[derive(Debug)]
enum RetainedRows {
    Owned(Vec<Row>),
    Direct {
        origin: u64,
        kind: FrameType,
        layout: RowLayout,
        complete: bool,
    },
}

#[allow(
    clippy::large_enum_variant,
    reason = "borrowed comparison cursors stay on the stack without a per-frame allocation"
)]
pub(super) enum Rows<'a> {
    Owned(core::slice::Iter<'a, Row>),
    Direct(RowWalk<'a>),
}

impl Iterator for Rows<'_> {
    type Item = Result<Row, ContentError>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Owned(rows) => rows.next().copied().map(Ok),
            Self::Direct(rows) => rows.next(),
        }
    }
}

impl<'b> Store<'b> {
    /// A store of the frames after those of `base`.
    pub(in crate::v2) fn after(base: &'b Self) -> Self {
        Self {
            base: Some(base),
            retired_units: base.retired_units,
            ..Self::default()
        }
    }

    fn base_len(&self) -> u64 {
        self.base.map_or(0, Store::len)
    }

    /// The ordinary position the next frame takes.
    fn len(&self) -> u64 {
        self.base_len() + self.facts.len() as u64
    }

    pub(super) fn fact(&self, position: u64) -> Option<Fact> {
        if position < self.base_len() {
            return self.base.and_then(|base| base.fact(position));
        }
        let at = usize::try_from(position - self.base_len()).ok()?;
        self.facts.get(at).copied()
    }

    pub(super) fn rows_at<'a>(
        &'a self,
        position: u64,
        targets: &'a dyn ReferenceTargets,
        require_complete: bool,
    ) -> Option<(Rows<'a>, RowScope)> {
        if position < self.base_len() {
            return self.base?.rows_at(position, targets, require_complete);
        }
        let (rows, scope) = self.rows.get(&position)?;
        let rows = match rows {
            RetainedRows::Owned(rows) => Rows::Owned(rows.iter()),
            RetainedRows::Direct {
                origin,
                kind,
                layout,
                complete,
            } => {
                if require_complete && !complete {
                    return None;
                }
                let TargetLookup::Verified(bytes) = targets.lookup(*origin, *kind as u64) else {
                    return None;
                };
                Rows::Direct(layout.walk(bytes).ok()?)
            }
        };
        Some((rows, *scope))
    }

    fn units_at(&self, position: u64) -> Option<&Units> {
        self.units
            .get(&position)
            .or_else(|| self.base.and_then(|base| base.units_at(position)))
    }

    fn forward_units_at(&self, position: u64) -> Option<&ForwardUnits> {
        self.forward_units
            .get(&position)
            .or_else(|| self.base.and_then(|base| base.forward_units_at(position)))
    }

    /// Whether a frame before `position` could hide terms or rows.
    pub(super) fn opaque_before(&self, position: u64) -> bool {
        self.first_opaque.is_some_and(|first| first <= position)
            || self.base.is_some_and(|base| base.opaque_before(position))
    }

    /// Whether original term-definition metadata is unavailable at this point.
    pub(super) fn missing_terms_before(&self, position: u64) -> bool {
        self.first_missing_terms
            .is_some_and(|first| first < position)
            || self
                .base
                .is_some_and(|base| base.missing_terms_before(position))
    }

    /// Record an admitted ordinary position or an unavailable source.
    /// Transparent frames leave the ordinary comparison positions unchanged.
    pub(in crate::v2) fn frame(
        &mut self,
        position: u64,
        class: FrameClass,
        fact: Fact,
    ) -> Result<(), TryReserveError> {
        match class {
            FrameClass::Transparent => return Ok(()),
            FrameClass::NoIdentifier => {
                self.first_opaque.get_or_insert(position);
                return Ok(());
            }
            FrameClass::Index | FrameClass::Counted => {}
        }
        let at = usize::try_from(position.saturating_sub(self.base_len())).unwrap_or(usize::MAX);
        let next = self.len();
        while self.facts.len() < at {
            crate::v2::fields::push(&mut self.facts, Fact::UNKNOWN)?;
        }
        crate::v2::fields::push(&mut self.facts, fact)?;
        if next < position || fact.opaque_source {
            self.first_opaque.get_or_insert(next + 1);
        }
        Ok(())
    }

    /// Keep the rows a row frame at `position` contributed.
    pub(in crate::v2) fn retain_rows(
        &mut self,
        position: u64,
        rows: Vec<Row>,
        scope: RowScope,
    ) -> Result<(), TryReserveError> {
        self.rows.try_reserve(1)?;
        self.rows
            .insert(position, (RetainedRows::Owned(rows), scope));
        Ok(())
    }

    /// Keep a descriptor for a clear forward row payload.
    ///
    /// A failed reservation leaves this frame unavailable for row comparison.
    pub(in crate::v2) fn retain_direct_rows(
        &mut self,
        (position, origin, kind): (u64, u64, FrameType),
        layout: RowLayout,
        scope: RowScope,
        complete: bool,
    ) {
        if self.rows.try_reserve(1).is_ok() {
            self.rows.insert(
                position,
                (
                    RetainedRows::Direct {
                        origin,
                        kind,
                        layout,
                        complete,
                    },
                    scope,
                ),
            );
        } else {
            self.rows.remove(&position);
        }
    }
}

/// What the reader holds of one unit occurrence (P4 §1.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::v2) enum Occurrence {
    /// A blob or chunk body, or a pack member, whose own digest verified.
    Verified {
        digest: [u8; DIGEST_LENGTH],
        length: u64,
    },
    /// A unit whose digest or declaration did not verify.
    Unavailable,
    /// A pack member that is a recipe: no bytes to select.
    Ineligible,
}

/// The occurrences of one frame: a whole body, or a pack's directory.
#[derive(Debug)]
pub(in crate::v2) enum Units {
    Whole(Occurrence),
    Members(Vec<Occurrence>),
}

/// The remaining occurrences in a forward frame, with ranges in one direct
/// payload. A pack retains the original ordinals as its prefix is retired.
#[derive(Debug)]
struct ForwardUnits {
    origin: u64,
    kind: FrameType,
    members: ForwardMembers,
}

type ForwardMember = (Occurrence, Option<Range<usize>>);

#[derive(Debug)]
enum ForwardMembers {
    Whole(ForwardMember),
    Pack {
        first: u64,
        remaining: VecDeque<ForwardMember>,
    },
}

impl ForwardUnits {
    fn get(&self, member: u64) -> Option<&ForwardMember> {
        match &self.members {
            ForwardMembers::Whole(unit) => (member == 0).then_some(unit),
            ForwardMembers::Pack { first, remaining } => {
                remaining.get(usize::try_from(member.checked_sub(*first)?).ok()?)
            }
        }
    }

    fn retire_members(&mut self, through: u64) {
        let ForwardMembers::Pack { first, remaining } = &mut self.members else {
            return;
        };
        let count = through
            .saturating_add(1)
            .saturating_sub(*first)
            .min(remaining.len() as u64) as usize;
        *first += count as u64;
        if count == remaining.len() {
            // The empty pack still disproves any greater member ordinal.
            drop(core::mem::take(remaining));
        } else {
            drop(remaining.drain(..count));
        }
    }
}

/// The outcome of resolving the target of a `string_index` claim.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::v2) enum Located {
    /// The claim names no eligible occurrence, or names it falsely.
    Contradicted,
    /// The occurrence is not available to compare.
    Unverified,
    /// The occurrence verified under this name; its bytes are to be tested.
    Unit([u8; DIGEST_LENGTH]),
}

/// The claim a `string_index` content record makes about its occurrence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::v2) struct UnitClaim<'a> {
    pub(in crate::v2) target: u64,
    pub(in crate::v2) member: Option<u64>,
    pub(in crate::v2) algorithm: u64,
    pub(in crate::v2) digest: &'a [u8],
    pub(in crate::v2) length: u64,
    pub(in crate::v2) attested: bool,
}

impl UnitClaim<'_> {
    /// Read the claim from an admitted content record.
    pub(in crate::v2) fn read(mut content: crate::v2::fields::Fields<'_>) -> Option<UnitClaim<'_>> {
        content.record(6).ok()?;
        let target = content.uint().ok()?;
        let member = content.option(crate::v2::fields::Fields::uint).ok()?;
        content.record(2).ok()?;
        let algorithm = content.uint().ok()?;
        let digest = content.bytes().ok()?;
        let length = content.uint().ok()?;
        content.uint().ok()?;
        let attested = content.uint().ok()? == crate::v2::SummaryLaw::ExclusionAttested as u64;
        Some(UnitClaim {
            target,
            member,
            algorithm,
            digest,
            length,
            attested,
        })
    }
}

impl Store<'_> {
    /// Retain admitted forward source records. A comparison refusal leaves
    /// the affected source unavailable and keeps the ordinary frame intact.
    pub(in crate::v2) fn retain_forward_source(
        &mut self,
        position: u64,
        kind: FrameType,
        source: Option<super::source_compare::Source>,
    ) {
        if kind == FrameType::Sealed {
            return;
        }
        if let Some(source) = source
            && self.retain_source(position, source).is_ok()
        {
            return;
        }
        self.sources.remove(&position);
        if kind == FrameType::Terms {
            self.first_missing_terms.get_or_insert(position);
        }
    }

    /// Keep the occurrences of the unit frame at `position`.
    pub(in crate::v2) fn retain_units(
        &mut self,
        position: u64,
        units: Units,
    ) -> Result<(), TryReserveError> {
        self.units.try_reserve(1)?;
        self.units.insert(position, units);
        Ok(())
    }

    /// Keep the source records of the clear frame at `position`.
    pub(in crate::v2) fn retain_source(
        &mut self,
        position: u64,
        mut source: super::source_compare::Source,
    ) -> Result<(), TryReserveError> {
        use super::source_compare::{Mark, Source, Taint};
        self.sources.try_reserve(1)?;
        if let Source::Terms { marks, .. } = &mut source {
            let inline = marks
                .iter()
                .filter(|(_, mark)| matches!(mark, Mark::Inline(_)))
                .count();
            self.inline.try_reserve(inline)?;
            self.tainted.try_reserve(marks.len() - inline)?;
            for (id, mark) in core::mem::take(marks) {
                let taint = match mark {
                    Mark::Literal => Taint::Literal,
                    Mark::Octets => Taint::Octets,
                    Mark::Inline(value) => {
                        self.inline.insert(id, value);
                        continue;
                    }
                    Mark::Triple(components) => {
                        if components
                            .iter()
                            .all(|component| self.taint(*component).is_none())
                        {
                            continue;
                        }
                        Taint::Triple
                    }
                };
                self.tainted.insert(id, taint);
            }
        }
        self.sources.insert(position, source);
        Ok(())
    }

    /// How the definition `id` depends on a by-reference definition, or
    /// `None` when it does not.
    pub(super) fn taint(&self, id: u64) -> Option<super::source_compare::Taint> {
        self.tainted
            .get(&id)
            .copied()
            .or_else(|| self.base.and_then(|base| base.taint(id)))
    }

    pub(super) fn inline(&self, id: u64) -> Option<Typed> {
        self.inline
            .get(&id)
            .copied()
            .or_else(|| self.base.and_then(|base| base.inline(id)))
    }

    pub(super) fn source_at(&self, position: u64) -> Option<&super::source_compare::Source> {
        self.sources
            .get(&position)
            .or_else(|| self.base.and_then(|base| base.source_at(position)))
    }

    /// Keep the occurrences of a forward unit frame. The verified parts
    /// refer to ranges of the decoded payload at the direct origin.
    pub(in crate::v2) fn retain_unit_frame(
        &mut self,
        position: u64,
        origin: u64,
        kind: FrameType,
        members: Vec<ForwardMember>,
    ) -> Result<(), TryReserveError> {
        let members = if kind == FrameType::Pack {
            ForwardMembers::Pack {
                first: 0,
                remaining: members.into(),
            }
        } else if let Some(unit) = members.into_iter().next() {
            ForwardMembers::Whole(unit)
        } else {
            return Ok(());
        };
        let mut units = ForwardUnits {
            origin,
            kind,
            members,
        };
        if let Some((target, member)) = self.retired_units {
            if position < target || (position == target && kind != FrameType::Pack) {
                return Ok(());
            }
            if position == target
                && let Some(member) = member
            {
                units.retire_members(member);
            }
        }
        self.forward_units.try_reserve(1)?;
        self.forward_units.insert(position, units);
        Ok(())
    }

    /// Release comparison inputs through an admitted index's target. Direct
    /// payloads and facts are owned independently. A provisional store can
    /// retire only its own occurrences.
    pub(in crate::v2) fn retire_unit_frames(&mut self, intervals: &Intervals) {
        let Some(admitted) = intervals.string_order else {
            return;
        };
        let (target, member) = admitted;
        let previous = self.retired_units.replace(admitted);
        let base = self.base_len();
        let first = previous.map_or(base, |(position, _)| position.max(base));
        for position in first..target.min(self.len()) {
            self.forward_units.remove(&position);
        }
        if let Some(units) = self.forward_units.get_mut(&target) {
            if units.kind == FrameType::Pack {
                if let Some(member) = member {
                    units.retire_members(member);
                }
            } else {
                self.forward_units.remove(&target);
            }
        }
    }

    /// Resolve a verified occurrence in the active direct-payload history.
    pub(in crate::v2) fn body<'t>(
        &self,
        claim: &UnitClaim<'_>,
        targets: &'t impl ReferenceTargets,
    ) -> Option<&'t [u8]> {
        let units = self.forward_units_at(claim.target)?;
        let (_, range) = units.get(claim.member.unwrap_or(0))?;
        let TargetLookup::Verified(payload) = targets.lookup(units.origin, units.kind as u64)
        else {
            return None;
        };
        payload.get(range.clone()?)
    }

    /// Resolve the occurrence a claim at ordinary position `index` names.
    pub(in crate::v2) fn locate(&self, claim: &UnitClaim<'_>, index: u64) -> Located {
        if claim.target >= index {
            return Located::Contradicted;
        }
        let Some(fact) = self.fact(claim.target) else {
            return Located::Unverified;
        };
        let occurrence = match (fact.kind, claim.member) {
            (None, _) => return Located::Unverified,
            (Some(FrameType::Blob | FrameType::Chunk), None) | (Some(FrameType::Pack), Some(_)) => {
                if let Some(units) = self.forward_units_at(claim.target) {
                    match units.get(claim.member.unwrap_or(0)) {
                        Some((occurrence, _)) => *occurrence,
                        None => return Located::Contradicted,
                    }
                } else {
                    match (self.units_at(claim.target), claim.member) {
                        (Some(Units::Whole(occurrence)), None) => *occurrence,
                        (Some(Units::Members(members)), Some(member)) => {
                            match usize::try_from(member).ok().and_then(|at| members.get(at)) {
                                Some(occurrence) => *occurrence,
                                None => return Located::Contradicted,
                            }
                        }
                        _ => return Located::Unverified,
                    }
                }
            }
            _ => return Located::Contradicted,
        };
        match occurrence {
            Occurrence::Ineligible => Located::Contradicted,
            Occurrence::Unavailable => Located::Unverified,
            Occurrence::Verified { digest, length } => {
                if claim.algorithm == crate::v2::BLAKE3_256
                    && claim.digest == digest
                    && claim.length == length
                {
                    Located::Unit(digest)
                } else {
                    Located::Contradicted
                }
            }
        }
    }
}

/// The claims an entry made and what the comparison found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::v2) struct Outcome {
    pub(in crate::v2) range: Option<SummaryClaim>,
    pub(in crate::v2) membership: Option<SummaryClaim>,
}

impl Outcome {
    /// The range and membership outcomes, in kind order.
    pub(in crate::v2) const fn claims(self) -> [Option<SummaryClaim>; 2] {
        [self.range, self.membership]
    }
}

/// Compare every entry of `entries` over the interval `[first, first + count)`.
pub(in crate::v2) fn compare(
    store: &mut Store<'_>,
    entries: &Entries<'_>,
    interval: (u64, u64),
    summary_position: u64,
    context: (&SegmentDictionary, &RdfFold, Option<DictionaryPrefix<'_>>),
    references: Option<&ByReferenceTerms>,
    targets: &dyn ReferenceTargets,
) -> Result<Outcome, TryReserveError> {
    let (dictionary, fold, prefix) = context;
    let (first, count) = interval;
    // A sealed frame, or one that could contribute terms or rows unseen,
    // anywhere through the summary leaves every claim unverified.
    if store.opaque_before(summary_position) || store.missing_terms_before(summary_position) {
        return Ok(Outcome {
            range: entries.range.as_ref().map(|_| SummaryClaim::Unverified),
            membership: entries
                .membership
                .as_ref()
                .map(|_| SummaryClaim::Unverified),
        });
    }
    let mut digests = Digests {
        fold,
        prefix: prefix.map(|prefix| prefix.fold),
        known: core::mem::take(&mut store.digests),
        base: store.base.map(|base| &base.digests),
        borrowed_languages: None,
        pending: Vec::new(),
    };
    let mut range = entries
        .range
        .as_ref()
        .map(|entry| RangeComparison::new(entry, context, references));
    let mut membership = entries
        .membership
        .as_ref()
        .map(|entry| (entry, SummaryClaim::Verified));
    let mut complete = true;
    for position in first..first.saturating_add(count) {
        let Some(fact) = store.fact(position) else {
            complete = false;
            continue;
        };
        if !fact.rows {
            continue;
        }
        let Some((rows, scope)) = store
            .rows_at(position, targets, false)
            .filter(|_| fact.folded)
        else {
            complete = false;
            continue;
        };
        for row in rows {
            let Ok(row) = row else {
                complete = false;
                break;
            };
            if let Some(range) = &mut range {
                range.observe(row, scope, store);
            }
            if let Some((entry, claim)) = &mut membership {
                let resolved = dictionary.resolve_scoped_row_after(row, scope, prefix);
                match observe_membership(entry, *claim, row, resolved, store, &mut digests) {
                    Ok(observed) => *claim = observed,
                    Err(error) => {
                        store.digests = digests.known;
                        return Err(error);
                    }
                }
            }
        }
    }
    store.digests = digests.known;
    Ok(Outcome {
        range: range.map(|range| range.finish(complete)),
        membership: membership.map(|(_, claim)| {
            if complete {
                claim
            } else {
                SummaryClaim::Unverified
            }
        }),
    })
}

/// Compare range extrema as each resolved quad arrives.
struct RangeComparison<'a> {
    entry: &'a RangeEntry,
    dictionary: &'a SegmentDictionary,
    prefix: Option<DictionaryPrefix<'a>>,
    references: Option<&'a ByReferenceTerms>,
    predicate: Result<TermId, SummaryClaim>,
    finding: Option<SummaryClaim>,
    least: Option<Typed>,
    greatest: Option<Typed>,
}

impl<'a> RangeComparison<'a> {
    fn new(
        entry: &'a RangeEntry,
        (dictionary, fold, prefix): (
            &'a SegmentDictionary,
            &RdfFold,
            Option<DictionaryPrefix<'a>>,
        ),
        references: Option<&'a ByReferenceTerms>,
    ) -> Self {
        let predicate = match dictionary.readable_after(entry.predicate, prefix) {
            Some(predicate)
                if matches!(
                    fold.term_after(predicate, prefix.map(|prefix| prefix.fold)),
                    Some(Term::Iri(_))
                ) =>
            {
                Ok(predicate)
            }
            Some(_) => Err(SummaryClaim::Contradicted),
            // A forward-admitted literal or triple identifies a non-IRI
            // without needing the referenced octets.
            None if references
                .is_some_and(|terms| terms.contains_after(entry.predicate, prefix)) =>
            {
                Err(SummaryClaim::Contradicted)
            }
            None => Err(SummaryClaim::Unverified),
        };
        Self {
            entry,
            dictionary,
            prefix,
            references,
            predicate,
            finding: None,
            least: None,
            greatest: None,
        }
    }

    fn observe(&mut self, row: Row, scope: RowScope, store: &Store<'_>) {
        let (Row::Quad([_, written_predicate, object], _), Ok(predicate), finding) =
            (row, self.predicate, self.finding)
        else {
            return;
        };
        if finding == Some(SummaryClaim::Unverified) {
            return;
        }
        let in_scope = |id| scope.defines(id) && scope.admits(id);
        let readable = |id| self.dictionary.readable_after(id, self.prefix);
        let by_reference = |id| {
            self.references
                .is_some_and(|references| references.contains_after(id, self.prefix))
        };
        if !in_scope(written_predicate) {
            self.finding = Some(SummaryClaim::Unverified);
            return;
        }
        let Some(p) = readable(written_predicate) else {
            if !by_reference(written_predicate) {
                self.finding = Some(SummaryClaim::Unverified);
            }
            return;
        };
        if p != predicate {
            return;
        }
        if !in_scope(object) || (readable(object).is_none() && !by_reference(object)) {
            self.finding = Some(SummaryClaim::Unverified);
            return;
        }
        let Some(value) = store
            .inline(object)
            .filter(|value| value.kind() == self.entry.kind)
        else {
            self.finding = Some(SummaryClaim::Contradicted);
            return;
        };
        if finding.is_some() {
            return;
        }
        if self.least.is_none_or(|least| value < least) {
            self.least = Some(value);
        }
        if self.greatest.is_none_or(|greatest| value > greatest) {
            self.greatest = Some(value);
        }
    }

    fn finish(self, complete: bool) -> SummaryClaim {
        if !complete {
            return SummaryClaim::Unverified;
        }
        if let Err(claim) = self.predicate {
            return claim;
        }
        self.finding.unwrap_or_else(|| {
            if (self.least, self.greatest) == (Some(self.entry.min), Some(self.entry.max)) {
                SummaryClaim::Verified
            } else {
                SummaryClaim::Contradicted
            }
        })
    }
}

fn observe_membership(
    entry: &MembershipEntry<'_>,
    claim: SummaryClaim,
    row: Row,
    resolved: RowDisposition,
    store: &Store<'_>,
    digests: &mut Digests<'_>,
) -> Result<SummaryClaim, TryReserveError> {
    if claim == SummaryClaim::Unverified {
        return Ok(claim);
    }
    let RowDisposition::Accepted(line) = resolved else {
        return Ok(SummaryClaim::Unverified);
    };
    // A tainted or unreadable row leaves membership unverified even if an
    // earlier occurrence gave a negative answer. No more filter probes are
    // needed after that negative answer.
    if super::source_compare::row_ids(row)
        .into_iter()
        .flatten()
        .any(|id| store.taint(id).is_some())
    {
        return Ok(SummaryClaim::Unverified);
    }
    if claim == SummaryClaim::Contradicted {
        return Ok(claim);
    }
    let terms = match line {
        Line::Quad([s, p, o], graph) => [Some(s), Some(p), Some(o), graph],
        Line::ReifierBinding([reifier, triple], graph) => {
            [Some(reifier), Some(triple), graph, None]
        }
        Line::Annotation([reifier, p, o], _, graph) => [Some(reifier), Some(p), Some(o), graph],
        Line::EmptyGraph(graph) => [Some(graph), None, None, None],
    };
    for term in terms.into_iter().flatten() {
        let digest = match digests.of(term) {
            Ok(digest) => digest,
            Err(ComparisonError::Unavailable) => return Ok(SummaryClaim::Unverified),
            Err(ComparisonError::Resource(error)) => return Err(error),
        };
        if !present(entry, &digest) {
            return Ok(SummaryClaim::Contradicted);
        }
    }
    Ok(SummaryClaim::Verified)
}

pub(super) fn present(entry: &MembershipEntry<'_>, digest: &[u8; 32]) -> bool {
    (0..entry.hashes).all(|index| {
        let position = position_in(entry.bits, index, entry.seed, digest);
        entry.filter[(position / 8) as usize] & (1 << (position % 8)) != 0
    })
}

#[derive(Debug, Default)]
struct DigestCache {
    terms: FastMap<TermId, [u8; 32]>,
    datatypes: FastMap<TermId, [u8; 32]>,
    languages: FastMap<String, [u8; 32]>,
}

#[derive(Debug)]
pub(super) enum ComparisonError {
    Unavailable,
    Resource(TryReserveError),
}

thin_rust_error::variant_from! { ComparisonError { Resource(TryReserveError) } }

/// The digest `D` of each term, computed once per term (P5-23b).
pub(super) struct Digests<'a> {
    fold: &'a RdfFold,
    prefix: Option<&'a RdfFold>,
    known: DigestCache,
    base: Option<&'a DigestCache>,
    borrowed_languages: Option<FastMap<&'a str, [u8; 32]>>,
    pending: Vec<(TermId, bool)>,
}

impl<'a> Digests<'a> {
    pub(super) fn new(fold: &'a RdfFold, prefix: Option<&'a RdfFold>) -> Self {
        Self {
            fold,
            prefix,
            known: DigestCache::default(),
            base: None,
            borrowed_languages: None,
            pending: Vec::new(),
        }
    }

    pub(super) fn external(fold: &'a RdfFold) -> Self {
        let mut digests = Self::new(fold, None);
        digests.borrowed_languages = Some(FastMap::default());
        digests
    }

    pub(super) fn of(&mut self, term: TermId) -> Result<[u8; 32], ComparisonError> {
        if let Some(digest) = self.cached(term) {
            return Ok(digest);
        }
        self.pending.clear();
        self.pending.try_reserve(1)?;
        self.pending.push((term, false));
        let fold = self.fold;
        while let Some((id, ready)) = self.pending.pop() {
            if self.cached(id).is_some() {
                continue;
            }
            let value = fold
                .term_after(id, self.prefix)
                .ok_or(ComparisonError::Unavailable)?;
            if !ready && let Term::Triple(components) = value {
                self.pending.try_reserve(4)?;
                self.pending.push((id, true));
                self.pending
                    .extend(components.iter().map(|&component| (component, false)));
                continue;
            }
            let digest = self.compute(value)?;
            self.known.terms.try_reserve(1)?;
            self.known.terms.insert(id, digest);
        }
        self.cached(term).ok_or(ComparisonError::Unavailable)
    }

    fn cached(&self, term: TermId) -> Option<[u8; 32]> {
        self.known
            .terms
            .get(&term)
            .or_else(|| self.base?.terms.get(&term))
            .copied()
    }

    fn datatype(&mut self, id: TermId, text: &str) -> Result<[u8; 32], TryReserveError> {
        if let Some(digest) = self
            .known
            .datatypes
            .get(&id)
            .or_else(|| self.base?.datatypes.get(&id))
        {
            return Ok(*digest);
        }
        let digest = annotation_digest(text);
        self.known.datatypes.try_reserve(1)?;
        self.known.datatypes.insert(id, digest);
        Ok(digest)
    }

    fn language(&mut self, text: &'a str) -> Result<[u8; 32], TryReserveError> {
        if let Some(languages) = &mut self.borrowed_languages {
            if let Some(&digest) = languages.get(text) {
                return Ok(digest);
            }
            let digest = annotation_digest(text);
            languages.try_reserve(1)?;
            languages.insert(text, digest);
            return Ok(digest);
        }
        if let Some(digest) = self
            .known
            .languages
            .get(text)
            .or_else(|| self.base?.languages.get(text))
        {
            return Ok(*digest);
        }
        let digest = annotation_digest(text);
        let mut key = String::new();
        key.try_reserve_exact(text.len())?;
        key.push_str(text);
        self.known.languages.try_reserve(1)?;
        self.known.languages.insert(key, digest);
        Ok(digest)
    }

    fn compute(&mut self, term: &'a Term<'_>) -> Result<[u8; 32], ComparisonError> {
        Ok(match term {
            Term::Iri(text) => TermKey::Iri(text).digest(),
            Term::Blank { label, .. } => TermKey::Blank(label).digest(),
            Term::Typed { lexical, datatype } => {
                let fold = self.fold;
                let Some(Term::Iri(text)) = fold.term_after(*datatype, self.prefix) else {
                    return Err(ComparisonError::Unavailable);
                };
                literal_digest(
                    lexical,
                    TermKeyForm::Typed,
                    &self.datatype(*datatype, text)?,
                )
            }
            Term::Language {
                lexical,
                language,
                direction,
            } => literal_digest(
                lexical,
                match direction {
                    None => TermKeyForm::Language,
                    Some(LiteralDirection::LeftToRight) => TermKeyForm::LanguageLtr,
                    Some(LiteralDirection::RightToLeft) => TermKeyForm::LanguageRtl,
                },
                &self.language(language)?,
            ),
            Term::Triple([s, p, o]) => TermKey::Triple([
                self.cached(*s).ok_or(ComparisonError::Unavailable)?,
                self.cached(*p).ok_or(ComparisonError::Unavailable)?,
                self.cached(*o).ok_or(ComparisonError::Unavailable)?,
            ])
            .digest(),
        })
    }
}

pub(in crate::v2) struct ComparedSummary {
    pub claims: [Option<SummaryClaim>; 2],
    pub selection: Option<((u64, u64), super::EvidenceEntries)>,
}

/// The R19 claims of an admitted `summary` over the retained facts of its
/// segment, or `None` when its content record or payload cannot be read.
pub(in crate::v2) fn compare_summary_frame(
    store: &mut Store<'_>,
    content: crate::v2::fields::Fields<'_>,
    payload: &[u8],
    position: u64,
    (dictionary, fold, prefix, references, registry): (
        &SegmentDictionary,
        &RdfFold,
        Option<DictionaryPrefix<'_>>,
        &ByReferenceTerms,
        NonZeroU64,
    ),
    capture_selection: bool,
    targets: &dyn ReferenceTargets,
) -> Result<Option<ComparedSummary>, TryReserveError> {
    let (Some(interval), Ok(entries)) =
        (super::interval(content), super::entries(payload, registry))
    else {
        return Ok(None);
    };
    let context = (dictionary, fold, prefix);
    let outcome = compare(
        store,
        &entries,
        interval,
        position,
        context,
        Some(references),
        targets,
    )?;
    let selection = if capture_selection {
        Some((
            interval,
            super::EvidenceEntries::new(&entries, payload, outcome, context)?,
        ))
    } else {
        None
    };
    Ok(Some(ComparedSummary {
        claims: outcome.claims(),
        selection,
    }))
}

/// The R19 claim of an admitted `string_index` over the occurrences the
/// reader retained, tested against the bytes `unit` returns for a verified
/// occurrence by its digest.
pub(in crate::v2) fn compare_string_index_frame<'u>(
    store: &Store<'_>,
    content: crate::v2::fields::Fields<'_>,
    payload: &[u8],
    position: u64,
    unit: impl FnOnce(&UnitClaim<'_>, &[u8; DIGEST_LENGTH]) -> Option<&'u [u8]>,
) -> Option<SummaryClaim> {
    let claim = UnitClaim::read(content)?;
    Some(match store.locate(&claim, position) {
        Located::Contradicted => SummaryClaim::Contradicted,
        Located::Unverified => SummaryClaim::Unverified,
        Located::Unit(digest) => match unit(&claim, &digest)
            .and_then(|bytes| super::unit_filter::payload_holds_unit(payload, bytes))
        {
            Some(true) => SummaryClaim::Verified,
            Some(false) => SummaryClaim::Contradicted,
            None => SummaryClaim::Unverified,
        },
    })
}
