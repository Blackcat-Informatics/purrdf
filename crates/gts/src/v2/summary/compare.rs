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
use crate::v2::rdf::{
    Line, LiteralDirection, LiteralValue, RdfFold, RowDisposition, RowScope, SegmentDictionary,
    Term, TermId,
};
use crate::v2::{FrameType, Row};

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
}

impl Fact {
    /// A frame the reader holds nothing of.
    pub(in crate::v2) const UNKNOWN: Self = Self {
        rows: false,
        folded: false,
        opaque_source: true,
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
        }
    }
}

/// The retained comparison inputs of one segment, by ordinary position.
#[derive(Debug, Default)]
pub(in crate::v2) struct Store {
    facts: Vec<Fact>,
    rows: FastMap<u64, (Vec<Row>, RowScope)>,
}

impl Store {
    /// The ordinary position the next frame takes.
    pub(in crate::v2) fn len(&self) -> u64 {
        self.facts.len() as u64
    }

    /// Record the ordinary frame at `position`. A position no frame was
    /// recorded for stands for a frame whose rows are unknown.
    pub(in crate::v2) fn frame(
        &mut self,
        position: u64,
        fact: Fact,
    ) -> Result<(), std::collections::TryReserveError> {
        let at = usize::try_from(position).unwrap_or(usize::MAX);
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
    store: &Store,
    entries: &Entries<'_>,
    interval: (u64, u64),
    summary_position: u64,
    context: (&SegmentDictionary, &RdfFold, NonZeroU64),
) -> Outcome {
    let (dictionary, fold, _registry) = context;
    let (first, count) = interval;
    // A sealed frame, or one that could contribute terms or rows unseen,
    // anywhere through the summary leaves every claim unverified.
    let through = usize::try_from(summary_position).unwrap_or(usize::MAX);
    if store
        .facts
        .iter()
        .take(through)
        .any(|fact| fact.opaque_source)
    {
        return Outcome {
            range: entries.range.as_ref().map(|_| SummaryClaim::Unverified),
            membership: entries
                .membership
                .as_ref()
                .map(|_| SummaryClaim::Unverified),
        };
    }
    let covered = (first..first.saturating_add(count)).filter_map(|position| {
        let index = usize::try_from(position).ok()?;
        store.facts.get(index).map(|fact| (position, *fact))
    });
    let mut frames = Vec::new();
    let mut complete = true;
    for (position, fact) in covered {
        if !fact.rows {
            continue;
        }
        match store.rows.get(&position) {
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
            .map(|entry| membership(entry, &frames, complete, dictionary, fold)),
    }
}

/// Resolve the rows of each frame, or `None` when a row is not readable.
fn lines(frames: &[(&[Row], RowScope)], dictionary: &SegmentDictionary) -> Option<Vec<Line>> {
    let mut lines = Vec::new();
    for (rows, scope) in frames {
        for &row in *rows {
            let RowDisposition::Accepted(line) = dictionary.resolve_scoped_row(row, *scope) else {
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
    let Some(lines) = complete.then(|| lines(frames, dictionary)).flatten() else {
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
    dictionary: &SegmentDictionary,
    fold: &RdfFold,
) -> SummaryClaim {
    let Some(lines) = complete.then(|| lines(frames, dictionary)).flatten() else {
        return SummaryClaim::Unverified;
    };
    let mut digests = Digests::new(fold);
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
struct Digests<'a> {
    fold: &'a RdfFold,
    known: FastMap<TermId, Option<[u8; 32]>>,
}

impl<'a> Digests<'a> {
    fn new(fold: &'a RdfFold) -> Self {
        Self {
            fold,
            known: FastMap::default(),
        }
    }

    fn of(&mut self, term: TermId) -> Option<[u8; 32]> {
        if let Some(known) = self.known.get(&term) {
            return *known;
        }
        let digest = self.compute(term);
        self.known.try_reserve(1).ok()?;
        self.known.insert(term, digest);
        digest
    }

    fn compute(&mut self, term: TermId) -> Option<[u8; 32]> {
        Some(match self.fold.term(term)? {
            Term::Iri(text) => TermKey::Iri(text).digest(),
            Term::Blank { label, .. } => TermKey::Blank(label).digest(),
            Term::Typed { lexical, datatype } => {
                let Term::Iri(datatype) = self.fold.term(*datatype)? else {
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
