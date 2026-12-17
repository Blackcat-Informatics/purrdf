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

use super::filter::{TermKey, TermKeyForm, position_in};
use super::{Entries, MembershipEntry, RangeEntry, Typed};
use crate::FastMap;
use crate::v2::rdf::dictionary::DictionaryPrefix;
use crate::v2::rdf::{
    Line, LiteralDirection, LiteralValue, RdfFold, RowDisposition, RowScope, SegmentDictionary,
    Term, TermId,
};
use crate::v2::{DIGEST_LENGTH, FrameType, Row};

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
    rows: FastMap<u64, (Vec<Row>, RowScope)>,
    units: FastMap<u64, Units>,
    /// The records of clear terms, bindings, suppression and blob frames.
    sources: FastMap<u64, super::source_compare::Source>,
    /// The definitions that depend on a by-reference one, by identifier.
    tainted: FastMap<u64, super::source_compare::Taint>,
    /// The bytes of each verified occurrence, by `(position, member)`, kept
    /// by a reader that does not retain its input.
    bodies: FastMap<(u64, u64), Vec<u8>>,
}

impl<'b> Store<'b> {
    /// A store of the frames after those of `base`.
    pub(in crate::v2) fn after(base: &'b Self) -> Self {
        Self {
            base: Some(base),
            ..Self::default()
        }
    }

    fn base_len(&self) -> u64 {
        self.base.map_or(0, Store::len)
    }

    /// The ordinary position the next frame takes.
    pub(in crate::v2) fn len(&self) -> u64 {
        self.base_len() + self.facts.len() as u64
    }

    pub(super) fn fact(&self, position: u64) -> Option<Fact> {
        if position < self.base_len() {
            return self.base.and_then(|base| base.fact(position));
        }
        let at = usize::try_from(position - self.base_len()).ok()?;
        self.facts.get(at).copied()
    }

    pub(super) fn rows_at(&self, position: u64) -> Option<&(Vec<Row>, RowScope)> {
        self.rows
            .get(&position)
            .or_else(|| self.base.and_then(|base| base.rows_at(position)))
    }

    fn units_at(&self, position: u64) -> Option<&Units> {
        self.units
            .get(&position)
            .or_else(|| self.base.and_then(|base| base.units_at(position)))
    }

    /// Whether a frame before `position` could hide terms or rows.
    pub(super) fn opaque_before(&self, position: u64) -> bool {
        let own = usize::try_from(position.saturating_sub(self.base_len())).unwrap_or(usize::MAX);
        self.facts.iter().take(own).any(|fact| fact.opaque_source)
            || self
                .base
                .is_some_and(|base| base.opaque_before(position.min(base.len())))
    }

    /// Record the ordinary frame at `position`. A position no frame was
    /// recorded for stands for a frame whose rows are unknown.
    pub(in crate::v2) fn frame(
        &mut self,
        position: u64,
        fact: Fact,
    ) -> Result<(), std::collections::TryReserveError> {
        let at = usize::try_from(position.saturating_sub(self.base_len())).unwrap_or(usize::MAX);
        while self.facts.len() < at {
            crate::v2::fields::push(&mut self.facts, Fact::UNKNOWN)?;
        }
        crate::v2::fields::push(&mut self.facts, fact)
    }

    /// Keep the rows a row frame at `position` contributed.
    pub(in crate::v2) fn retain_rows(
        &mut self,
        position: u64,
        rows: Vec<Row>,
        scope: RowScope,
    ) -> Result<(), std::collections::TryReserveError> {
        self.rows.try_reserve(1)?;
        self.rows.insert(position, (rows, scope));
        Ok(())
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
        Some(UnitClaim {
            target,
            member,
            algorithm,
            digest,
            length,
        })
    }
}

impl Store<'_> {
    /// Keep the occurrences of the unit frame at `position`.
    pub(in crate::v2) fn retain_units(
        &mut self,
        position: u64,
        units: Units,
    ) -> Result<(), std::collections::TryReserveError> {
        self.units.try_reserve(1)?;
        self.units.insert(position, units);
        Ok(())
    }

    /// Keep the source records of the clear frame at `position`.
    pub(in crate::v2) fn retain_source(
        &mut self,
        position: u64,
        mut source: super::source_compare::Source,
    ) -> Result<(), std::collections::TryReserveError> {
        use super::source_compare::{Mark, Source, Taint};
        if let Source::Terms { marks, .. } = &mut source {
            for (id, mark) in core::mem::take(marks) {
                let taint = match mark {
                    Mark::Literal => Taint::Literal,
                    Mark::Octets => Taint::Octets,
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
                self.tainted.try_reserve(1)?;
                self.tainted.insert(id, taint);
            }
        }
        self.sources.try_reserve(1)?;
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

    pub(super) fn source_at(&self, position: u64) -> Option<&super::source_compare::Source> {
        self.sources
            .get(&position)
            .or_else(|| self.base.and_then(|base| base.source_at(position)))
    }

    /// Keep the occurrences of the unit frame at `position`, and the bytes of
    /// each verified one, as a reader that does not retain its input sees
    /// them: one entry for a blob or chunk, one per member of a pack.
    pub(in crate::v2) fn retain_unit_frame(
        &mut self,
        position: u64,
        packed: bool,
        members: &[(Occurrence, Vec<u8>)],
    ) -> Result<(), std::collections::TryReserveError> {
        let mut occurrences = Vec::new();
        occurrences.try_reserve_exact(members.len())?;
        for (member, (occurrence, bytes)) in members.iter().enumerate() {
            occurrences.push(*occurrence);
            if matches!(occurrence, Occurrence::Verified { .. }) {
                self.retain_body(position, member as u64, bytes);
            }
        }
        if packed {
            return self.retain_units(position, Units::Members(occurrences));
        }
        match occurrences.first() {
            Some(occurrence) => self.retain_units(position, Units::Whole(*occurrence)),
            None => Ok(()),
        }
    }

    /// Keep the bytes of a verified occurrence; a refused allocation leaves
    /// the occurrence unavailable to compare.
    pub(in crate::v2) fn retain_body(&mut self, position: u64, member: u64, bytes: &[u8]) {
        let mut body = Vec::new();
        if body.try_reserve_exact(bytes.len()).is_ok() && self.bodies.try_reserve(1).is_ok() {
            body.extend_from_slice(bytes);
            self.bodies.insert((position, member), body);
        }
    }

    /// The retained bytes of the occurrence a claim names.
    pub(in crate::v2) fn body(&self, claim: &UnitClaim<'_>) -> Option<&[u8]> {
        let key = (claim.target, claim.member.unwrap_or(0));
        self.bodies
            .get(&key)
            .map(Vec::as_slice)
            .or_else(|| self.base.and_then(|base| base.body(claim)))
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
    store: &Store<'_>,
    entries: &Entries<'_>,
    interval: (u64, u64),
    summary_position: u64,
    context: (&SegmentDictionary, &RdfFold, NonZeroU64),
) -> Outcome {
    let (dictionary, fold, _registry) = context;
    let (first, count) = interval;
    // A sealed frame, or one that could contribute terms or rows unseen,
    // anywhere through the summary leaves every claim unverified.
    if store.opaque_before(summary_position) {
        return Outcome {
            range: entries.range.as_ref().map(|_| SummaryClaim::Unverified),
            membership: entries
                .membership
                .as_ref()
                .map(|_| SummaryClaim::Unverified),
        };
    }
    let covered = (first..first.saturating_add(count))
        .filter_map(|position| store.fact(position).map(|fact| (position, fact)));
    let mut frames = Vec::new();
    let mut complete = true;
    for (position, fact) in covered {
        if !fact.rows {
            continue;
        }
        match store.rows_at(position) {
            Some((rows, scope)) if fact.folded => frames.push((rows.as_slice(), *scope)),
            _ => complete = false,
        }
    }
    Outcome {
        range: entries
            .range
            .as_ref()
            .map(|entry| range(entry, &frames, complete, dictionary, fold)),
        membership: entries
            .membership
            .as_ref()
            .map(|entry| membership(entry, &frames, complete, (dictionary, fold, store))),
    }
}

/// Resolve the rows of each frame, or `None` when a row is not readable.
pub(super) fn lines(
    frames: &[(&[Row], RowScope)],
    dictionary: &SegmentDictionary,
    prefix: Option<DictionaryPrefix<'_>>,
) -> Option<Vec<Line>> {
    let mut lines = Vec::new();
    for (rows, scope) in frames {
        for &row in *rows {
            let RowDisposition::Accepted(line) =
                dictionary.resolve_scoped_row_after(row, *scope, prefix)
            else {
                return None;
            };
            lines.try_reserve(1).ok()?;
            lines.push(line);
        }
    }
    Some(lines)
}

fn range(
    entry: &RangeEntry,
    frames: &[(&[Row], RowScope)],
    complete: bool,
    dictionary: &SegmentDictionary,
    fold: &RdfFold,
) -> SummaryClaim {
    // A missing or unreadable predicate definition leaves the range
    // unverified; a readable one that is not an IRI contradicts it.
    let Some(predicate) = dictionary.readable_term(entry.predicate) else {
        return SummaryClaim::Unverified;
    };
    if !matches!(fold.term(predicate), Some(Term::Iri(_))) {
        return SummaryClaim::Contradicted;
    }
    let Some(lines) = complete.then(|| lines(frames, dictionary, None)).flatten() else {
        return SummaryClaim::Unverified;
    };
    let values: FastMap<TermId, &LiteralValue> = fold
        .values()
        .iter()
        .map(|(term, value)| (*term, value))
        .collect();
    let mut least: Option<Typed> = None;
    let mut greatest: Option<Typed> = None;
    for line in lines {
        let Line::Quad([_, p, object], _) = line else {
            continue;
        };
        if p != predicate {
            continue;
        }
        let Some(value) = values.get(&object).and_then(|value| Typed::of(value)) else {
            return SummaryClaim::Contradicted;
        };
        if value.kind() != entry.kind {
            return SummaryClaim::Contradicted;
        }
        if least.as_ref().is_none_or(|least| value < *least) {
            least = Some(value);
        }
        if greatest.as_ref().is_none_or(|greatest| value > *greatest) {
            greatest = Some(value);
        }
    }
    match (least, greatest) {
        (Some(least), Some(greatest)) if least == entry.min && greatest == entry.max => {
            SummaryClaim::Verified
        }
        _ => SummaryClaim::Contradicted,
    }
}

fn membership(
    entry: &MembershipEntry<'_>,
    frames: &[(&[Row], RowScope)],
    complete: bool,
    (dictionary, fold, store): (&SegmentDictionary, &RdfFold, &Store<'_>),
) -> SummaryClaim {
    // A row that uses a tag 5 or tag 7 definition, in a component or not,
    // leaves membership unverified (P5-23c).
    if frames.iter().any(|(rows, _)| {
        rows.iter().any(|&row| {
            super::source_compare::row_ids(row)
                .into_iter()
                .flatten()
                .any(|id| store.taint(id).is_some())
        })
    }) {
        return SummaryClaim::Unverified;
    }
    let Some(lines) = complete.then(|| lines(frames, dictionary, None)).flatten() else {
        return SummaryClaim::Unverified;
    };
    let mut digests = Digests::new(fold, None);
    for line in lines {
        let terms: [Option<TermId>; 4] = match line {
            Line::Quad([s, p, o], graph) => [Some(s), Some(p), Some(o), graph],
            Line::ReifierBinding([reifier, triple], graph) => {
                [Some(reifier), Some(triple), graph, None]
            }
            Line::Annotation([reifier, p, o], _, graph) => [Some(reifier), Some(p), Some(o), graph],
            Line::EmptyGraph(graph) => [Some(graph), None, None, None],
        };
        for term in terms.into_iter().flatten() {
            let Some(digest) = digests.of(term) else {
                return SummaryClaim::Unverified;
            };
            if !present(entry, &digest) {
                return SummaryClaim::Contradicted;
            }
        }
    }
    SummaryClaim::Verified
}

pub(super) fn present(entry: &MembershipEntry<'_>, digest: &[u8; 32]) -> bool {
    (0..entry.hashes).all(|index| {
        let position = position_in(entry.bits, index, entry.seed, digest);
        entry.filter[(position / 8) as usize] & (1 << (position % 8)) != 0
    })
}

/// The digest `D` of each term, computed once per term (P5-23b).
pub(super) struct Digests<'a> {
    fold: &'a RdfFold,
    prefix: Option<&'a RdfFold>,
    known: FastMap<TermId, Option<[u8; 32]>>,
}

impl<'a> Digests<'a> {
    pub(super) fn new(fold: &'a RdfFold, prefix: Option<&'a RdfFold>) -> Self {
        Self {
            fold,
            prefix,
            known: FastMap::default(),
        }
    }

    pub(super) fn of(&mut self, term: TermId) -> Option<[u8; 32]> {
        if let Some(known) = self.known.get(&term) {
            return *known;
        }
        let digest = self.compute(term);
        self.known.try_reserve(1).ok()?;
        self.known.insert(term, digest);
        digest
    }

    fn compute(&mut self, term: TermId) -> Option<[u8; 32]> {
        Some(match self.fold.term_after(term, self.prefix)? {
            Term::Iri(text) => TermKey::Iri(text).digest(),
            Term::Blank { label, .. } => TermKey::Blank(label).digest(),
            Term::Typed { lexical, datatype } => {
                let Term::Iri(datatype) = self.fold.term_after(*datatype, self.prefix)? else {
                    return None;
                };
                TermKey::Literal {
                    lexical,
                    form: TermKeyForm::Typed,
                    annotation: datatype,
                }
                .digest()
            }
            Term::Language {
                lexical,
                language,
                direction,
            } => TermKey::Literal {
                lexical,
                form: match direction {
                    None => TermKeyForm::Language,
                    Some(LiteralDirection::LeftToRight) => TermKeyForm::LanguageLtr,
                    Some(LiteralDirection::RightToLeft) => TermKeyForm::LanguageRtl,
                },
                annotation: language,
            }
            .digest(),
            Term::Triple([s, p, o]) => {
                let (s, p, o) = (*s, *p, *o);
                TermKey::Triple([self.of(s)?, self.of(p)?, self.of(o)?]).digest()
            }
        })
    }
}

/// The R19 claims of an admitted `summary` over the retained facts of its
/// segment, or `None` when its content record or payload cannot be read.
pub(in crate::v2) fn compare_summary_frame(
    store: &Store<'_>,
    content: crate::v2::fields::Fields<'_>,
    payload: &[u8],
    position: u64,
    context: (&SegmentDictionary, &RdfFold, NonZeroU64),
) -> Option<[Option<SummaryClaim>; 2]> {
    let interval = super::interval(content)?;
    let entries = super::entries(payload, context.2).ok()?;
    Some(compare(store, &entries, interval, position, context).claims())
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
