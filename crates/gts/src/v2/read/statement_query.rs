// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Exact statement selection over admitted row occurrences.

use core::ops::Range;
use std::collections::TryReserveError;

use super::binding_sources::SourceIndexRead;
use super::{InitialReadEvidence, SelectionCapture, read_with_observations};
use crate::FastSet;
use crate::v2::fields::push;
use crate::v2::sealing::SealingInputs;
use crate::v2::{
    Line, RdfFold, ReadError, ReadFailure, ReadGraph, ReadLimits, SignatureInputs, SourceDecision,
    SourceIndexEntry, SourceIndexFamily, StatementSourceProbe, Term, TermId, TripleComponent,
};

/// A statement pattern over handles from a single operand fold.
#[derive(Clone, Copy, Debug, Default)]
pub struct StatementPattern {
    /// Immediate subject, predicate and object tests on one reifier binding.
    /// An absent slot accepts any term at that position.
    pub components: [Option<TermId>; 3],
    /// An optional exact predicate on the joined annotation.
    pub annotation_predicate: Option<TermId>,
    /// An optional exact object on the joined annotation.
    pub annotation_object: Option<TermId>,
}

/// Selection over exact statements from a prepared source.
#[derive(Clone, Copy, Debug)]
pub struct StatementQuery<'a> {
    /// Fold that owns every handle in the pattern.
    pub operands: &'a RdfFold,
    /// Exact conditions on one binding and its joined annotations.
    pub pattern: StatementPattern,
    /// Include hidden rows in the answer and let them participate in the join.
    pub include_hidden: bool,
    /// Maximum payload bytes examined per index probe.
    pub payload_limit: u64,
    /// Maximum distinct locations returned per index probe.
    pub location_limit: u64,
}

/// A selected occurrence with its original P3 annotation count when applicable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct StatementOccurrence {
    /// File-relative segment ordinal.
    pub segment: u64,
    /// Ordinary position of the source frame and encoded row ordinal.
    pub location: [u64; 2],
    /// Whether the row came from an opened sealed frame.
    pub sealed: bool,
    /// The resolved reifier binding or annotation.
    pub line: Line,
    /// Whether the file's suppression record hides the occurrence.
    pub hidden: bool,
}

impl StatementOccurrence {
    /// Original annotation multiplicity, absent for a reifier binding.
    #[must_use]
    pub const fn annotation_count(self) -> Option<u64> {
        match self.line {
            Line::Annotation(_, count, _) => Some(count.get()),
            _ => None,
        }
    }

    fn position(&self) -> (u64, [u64; 2]) {
        (self.segment, self.location)
    }
}

#[derive(Debug, Default)]
pub(super) struct StatementRows {
    bindings: Vec<StatementOccurrence>,
    annotations: Vec<StatementOccurrence>,
    sealed: Vec<StatementOccurrence>,
}

impl StatementRows {
    pub(super) fn push(&mut self, row: StatementOccurrence) -> Result<(), TryReserveError> {
        match (row.sealed, row.line) {
            (true, Line::ReifierBinding(..) | Line::Annotation(..)) => push(&mut self.sealed, row),
            (false, Line::ReifierBinding(..)) => push(&mut self.bindings, row),
            (false, Line::Annotation(..)) => push(&mut self.annotations, row),
            _ => Ok(()),
        }
    }
}

/// The joined statement occurrences and the file identities they reference.
pub struct StatementMatches<'a> {
    rows: Vec<StatementOccurrence>,
    fold: &'a RdfFold,
    examined: usize,
}

purrdf_hash::debug_non_exhaustive!(['a] StatementMatches<'a> { examined });

impl StatementMatches<'_> {
    /// Selected rows in physical order, including duplicates across frames.
    #[must_use]
    pub fn rows(&self) -> &[StatementOccurrence] {
        &self.rows
    }

    /// Transfer the selected row buffer. Its term handles remain tied to the
    /// prepared source.
    #[must_use]
    pub fn into_rows(self) -> Vec<StatementOccurrence> {
        self.rows
    }

    /// Resolve a handle from a selected row, including nested dependencies.
    #[must_use]
    pub fn term(&self, id: TermId) -> Option<&Term<'static>> {
        self.fold.term(id)
    }

    /// Number of physical rows considered after applying signed postings.
    #[must_use]
    pub const fn examined_rows(&self) -> usize {
        self.examined
    }
}

/// Resolved statement rows and signed index evidence for one immutable image.
pub struct StatementQueryRead<'a> {
    evidence: StatementEvidence<'a>,
    fold: RdfFold,
}

pub(super) struct StatementEvidence<'a> {
    pub(super) sources: SourceIndexRead<'a>,
    rows: StatementRows,
}

purrdf_hash::debug_non_exhaustive!(['a] StatementQueryRead<'a> {});

impl<'a> StatementQueryRead<'a> {
    /// Prepare a complete file fold and bind its statement evidence to the
    /// authenticated audience and the supplied trust and sealing inputs.
    /// A generation one input returns `None`.
    ///
    /// # Errors
    /// Returns a whole-read, incomplete-content, width or allocation failure.
    #[expect(clippy::result_large_err, reason = "preserve the native read failure")]
    pub fn read(
        bytes: &'a [u8],
        limits: ReadLimits,
        signatures: &SignatureInputs<'_>,
        sealing: Option<&'a SealingInputs>,
        audience: &'a [u8],
    ) -> Result<Option<Self>, ReadError> {
        let evidence = InitialReadEvidence {
            selection: SelectionCapture::StatementRows,
            ..InitialReadEvidence::default()
        };
        let ReadGraph::Second(graph) =
            read_with_observations(bytes, limits, signatures, sealing, evidence)?
        else {
            return Ok(None);
        };
        let mut graph = graph.require_complete_content()?;
        Ok(Some(Self {
            evidence: StatementEvidence::take(&mut graph, limits, audience)?,
            fold: graph.rdf,
        }))
    }

    /// Match component tests on single binding rows and join annotations by
    /// resolved reifier across the file. An annotation test requires a
    /// matching annotation for each returned binding. Visible selection
    /// excludes suppressed rows before joining. Whole selection retains
    /// their suppression verdicts and original annotation counts.
    ///
    /// Missing or insufficient index evidence leaves affected rows eligible
    /// for exact matching. This method uses only evidence and rows admitted
    /// by the prepared read.
    ///
    /// # Errors
    /// Returns a native probe or allocation failure.
    #[expect(clippy::result_large_err, reason = "preserve the native read failure")]
    pub fn select(&self, query: StatementQuery<'_>) -> Result<StatementMatches<'_>, ReadError> {
        self.evidence.select(&self.fold, query)
    }
}

impl<'a> StatementEvidence<'a> {
    #[expect(clippy::result_large_err, reason = "preserve the native read failure")]
    pub(super) fn take(
        graph: &mut super::RdfGraph<'a>,
        limits: ReadLimits,
        audience: &'a [u8],
    ) -> Result<Self, ReadError> {
        let mut rows = graph.statement_rows.take().ok_or(ReadError {
            offset: 0,
            failure: ReadFailure::MissingContent,
        })?;
        // Complete reads settle deferred row frames in their original order.
        debug_assert!(
            rows.bindings
                .is_sorted_by_key(StatementOccurrence::position)
        );
        debug_assert!(
            rows.annotations
                .is_sorted_by_key(StatementOccurrence::position)
        );
        for row in rows
            .bindings
            .iter_mut()
            .chain(&mut rows.annotations)
            .chain(&mut rows.sealed)
        {
            row.hidden = graph.references.visible.hides_line(row.line);
        }
        // A refused, unused value can withhold the directory while leaving
        // every source row readable. In that case no interval can be pruned.
        let entries = graph
            .source_indexes
            .take()
            .map_or_else(Vec::new, |(_, entries)| entries);
        let sources = SourceIndexRead::from_evidence(audience, limits, entries);
        Ok(Self { sources, rows })
    }

    #[expect(clippy::result_large_err, reason = "preserve the native read failure")]
    pub(super) fn select<'f>(
        &self,
        fold: &'f RdfFold,
        query: StatementQuery<'_>,
    ) -> Result<StatementMatches<'f>, ReadError> {
        let probes = query.pattern.probes();
        let mut bindings = RowRanges::all(&self.rows.bindings).map_err(query_allocation)?;
        let mut annotations = RowRanges::all(&self.rows.annotations).map_err(query_allocation)?;
        let mut segment = None;
        let mut keys = [None; 5];
        for evidence in self.sources.entries() {
            if evidence.index().family != SourceIndexFamily::Statement || !evidence.restricts() {
                continue;
            }
            let index = evidence.index();
            if segment != Some(index.segment) {
                segment = Some(index.segment);
                keys.fill(None);
            }
            for (probe, cached) in probes.into_iter().zip(&mut keys) {
                let Some(probe) = probe else { continue };
                let plan = self.sources.select_retained(
                    evidence,
                    query.payload_limit,
                    query.location_limit,
                    |segment, limits| {
                        if let Some(key) = *cached {
                            return Ok(key);
                        }
                        let key = probe.key(query.operands, segment, limits)?;
                        *cached = Some(key);
                        Ok(key)
                    },
                )?;
                if plan.decision == SourceDecision::Restrict {
                    let candidates = if matches!(probe, StatementSourceProbe::Component { .. }) {
                        &mut bindings
                    } else {
                        &mut annotations
                    };
                    candidates
                        .intersect(index, &plan.locations)
                        .map_err(query_allocation)?;
                }
            }
        }
        let resolved = resolve_operands(query.operands, fold, probes).map_err(query_allocation)?;
        let mut rows = Vec::new();
        let mut examined = 0;
        for &row in bindings
            .rows()
            .chain(annotations.rows())
            .chain(&self.rows.sealed)
        {
            examined += 1;
            if (query.include_hidden || !row.hidden)
                && probes.iter().zip(resolved).all(|(&probe, resolved)| {
                    probe.is_none_or(|probe| {
                        !applies(probe, row.line)
                            || resolved.is_some_and(|id| matches_row(probe, id, row.line, fold))
                    })
                })
            {
                push(&mut rows, row).map_err(query_allocation)?;
            }
        }
        join_annotations(&mut rows, query.pattern)?;
        rows.sort_unstable_by_key(StatementOccurrence::position);
        Ok(StatementMatches {
            rows,
            fold,
            examined,
        })
    }
}

/// Sorted, disjoint candidate ranges in one physical row sequence.
struct RowRanges<'a> {
    rows: &'a [StatementOccurrence],
    ranges: Vec<Range<usize>>,
}

impl<'a> RowRanges<'a> {
    fn all(rows: &'a [StatementOccurrence]) -> Result<Self, TryReserveError> {
        let mut ranges = Vec::new();
        if !rows.is_empty() {
            push(&mut ranges, 0..rows.len())?;
        }
        Ok(Self { rows, ranges })
    }

    fn rows(&self) -> impl Iterator<Item = &'a StatementOccurrence> + '_ {
        self.ranges
            .iter()
            .flat_map(|range| &self.rows[range.clone()])
    }

    fn intersect(
        &mut self,
        index: SourceIndexEntry,
        locations: &[[u64; 2]],
    ) -> Result<(), TryReserveError> {
        let first = self.rows.partition_point(|row| {
            (row.segment, row.location[0]) < (index.segment, index.first_frame)
        });
        let last = first
            + self.rows[first..].partition_point(|row| {
                row.segment == index.segment
                    && row.location[0] - index.first_frame < index.frame_count
            });
        let from = self.ranges.partition_point(|range| range.end <= first);
        let to = self.ranges.partition_point(|range| range.start < last);
        if first == last || from == to {
            return Ok(());
        }
        let mut retained = Vec::new();
        retained.try_reserve_exact(locations.len().saturating_add(2))?;
        if self.ranges[from].start < first {
            retained.push(self.ranges[from].start..first);
        }
        let mut old = self.ranges[from..to].iter().peekable();
        for &location in locations {
            let Ok(ordinal) =
                self.rows[first..last].binary_search_by_key(&location, |row| row.location)
            else {
                continue;
            };
            let ordinal = first + ordinal;
            while old.next_if(|range| range.end <= ordinal).is_some() {}
            if old.peek().is_some_and(|range| range.contains(&ordinal)) {
                retained.push(ordinal..ordinal + 1);
            }
        }
        if let Some(range) = self.ranges.get(to - 1).filter(|range| range.end > last) {
            retained.push(last..range.end);
        }
        self.ranges
            .try_reserve(retained.len().saturating_sub(to - from))?;
        drop(self.ranges.splice(from..to, retained));
        Ok(())
    }
}

#[expect(clippy::result_large_err, reason = "preserve the native read failure")]
fn join_annotations(
    rows: &mut Vec<StatementOccurrence>,
    pattern: StatementPattern,
) -> Result<(), ReadError> {
    let mut bindings = FastSet::default();
    let mut annotations = FastSet::default();
    for row in rows.iter() {
        let (reifier, matches) = match row.line {
            Line::ReifierBinding([reifier, _], _) => (reifier, &mut bindings),
            Line::Annotation([reifier, ..], _, _) => (reifier, &mut annotations),
            _ => continue,
        };
        matches.try_reserve(1).map_err(query_allocation)?;
        matches.insert(reifier);
    }
    let require_annotation =
        pattern.annotation_predicate.is_some() || pattern.annotation_object.is_some();
    rows.retain(|row| match row.line {
        Line::ReifierBinding([reifier, _], _) => {
            !require_annotation || annotations.contains(&reifier)
        }
        Line::Annotation([reifier, ..], _, _) => bindings.contains(&reifier),
        _ => false,
    });
    Ok(())
}

impl StatementPattern {
    fn probes(self) -> [Option<StatementSourceProbe>; 5] {
        let [subject, predicate, object] = self.components;
        let part = |slot, term: Option<TermId>| {
            term.map(|term| StatementSourceProbe::Component { slot, term })
        };
        [
            part(TripleComponent::Subject, subject),
            part(TripleComponent::Predicate, predicate),
            part(TripleComponent::Object, object),
            self.annotation_predicate
                .map(StatementSourceProbe::AnnotationPredicate),
            self.annotation_object
                .map(StatementSourceProbe::AnnotationObject),
        ]
    }
}

fn applies(probe: StatementSourceProbe, line: Line) -> bool {
    matches!(
        (probe, line),
        (
            StatementSourceProbe::Component { .. },
            Line::ReifierBinding(..)
        ) | (
            StatementSourceProbe::AnnotationPredicate(_)
                | StatementSourceProbe::AnnotationObject(_),
            Line::Annotation(..)
        )
    )
}

fn matches_row(probe: StatementSourceProbe, expected: TermId, line: Line, fold: &RdfFold) -> bool {
    match (probe, line) {
        (StatementSourceProbe::Component { slot, .. }, Line::ReifierBinding([_, target], _)) => {
            matches!(fold.term(target), Some(Term::Triple(parts)) if parts[slot as usize] == expected)
        }
        (
            StatementSourceProbe::AnnotationPredicate(_),
            Line::Annotation([_, predicate, _], _, _),
        ) => predicate == expected,
        (StatementSourceProbe::AnnotationObject(_), Line::Annotation([_, _, object], _, _)) => {
            object == expected
        }
        _ => false,
    }
}

fn resolve_operands(
    operands: &RdfFold,
    source: &RdfFold,
    probes: [Option<StatementSourceProbe>; 5],
) -> Result<[Option<TermId>; 5], TryReserveError> {
    let handles = probes.map(|probe| match probe {
        Some(
            StatementSourceProbe::Component { term, .. }
            | StatementSourceProbe::AnnotationPredicate(term)
            | StatementSourceProbe::AnnotationObject(term),
        ) => Some(term.index()),
        _ => None,
    });
    let Some(last) = handles.into_iter().flatten().max() else {
        return Ok([None; 5]);
    };
    let count = operands.terms().len().min(last.saturating_add(1));
    let mut translated = Vec::new();
    translated.try_reserve_exact(count)?;
    for term in operands.terms().take(count) {
        let resolve = |id: TermId| translated.get(id.index()).copied().flatten();
        let mapped = match term {
            Term::Typed { lexical, datatype } => resolve(*datatype).map(|datatype| Term::Typed {
                lexical: std::borrow::Cow::Borrowed(lexical),
                datatype,
            }),
            Term::Triple([s, p, o]) => match (resolve(*s), resolve(*p), resolve(*o)) {
                (Some(s), Some(p), Some(o)) => Some(Term::Triple([s, p, o])),
                _ => None,
            },
            term => {
                translated.push(source.find_term(term));
                continue;
            }
        };
        translated.push(mapped.and_then(|term| source.find_term(&term)));
    }
    Ok(handles.map(|id| translated.get(id?).copied().flatten()))
}

fn query_allocation(error: TryReserveError) -> ReadError {
    ReadError {
        offset: 0,
        failure: ReadFailure::from(error),
    }
}
