// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

#![expect(
    clippy::result_large_err,
    reason = "preserve native replay causes without allocating on the refusal path"
)]

use core::fmt;
use std::collections::TryReserveError;
use std::io::{self, Write};

use purrdf_core::canonical_labelling::{
    Direction, FoldDigest, FoldLabelling, FoldLine, FoldRecord, FoldTerm, Kind, LabellingCapacity,
    Limit, LineSet, LoweringRefusal, Placement, Refusal, StatisticsRecord, ViewError, digest_fold,
    label_fold,
};
use purrdf_iri::vocab::rdf;
use purrdf_lex::cbor::head::{self, write_bytes, write_text};

use super::read::{ReadStop, StageTag};
use crate::FastMap;

mod check_labels;
mod check_structure;
mod report;
pub use check_labels::{
    CanonicalLabellingCheck, CanonicalLabellingDifference, CanonicalLabellingUnchecked,
};
pub(super) use check_structure::PackRegion;
pub use check_structure::{CanonicalStructureCheck, CanonicalStructureDifference};
pub use report::{
    CanonicalDifference, CanonicalDifferenceReason, CanonicalStorageCheck, SegmentCanonicalCheck,
};

use super::fields::Fields;
use super::read::OwnSegment;
use super::references::{LeafNode, write_blob_name, write_referent};
use super::{
    Binding, BlobEntry, Line, LiteralDirection, LiteralValue, RdfFold, RdfGraph, ReadError,
    ReferenceFold, ResolvedLeaf, Suppression, Term, TermId,
};

/// Canonical lines and positions for a GTS file fold.
#[derive(Debug)]
#[non_exhaustive]
pub struct ContentLabelling {
    /// The admitted set and its scoped blank and nested-term source identifiers.
    pub lines: LineSet,
    canonical_lines: Vec<Box<[u8]>>,
    placements: Vec<Placement>,
    statistics: StatisticsRecord,
    /// The content digest; absent when the fold contains a held row or entry.
    pub content_digest: Option<[u8; 32]>,
}

/// A fold exceeded a format capacity or the native labeller refused it.
#[derive(Debug)]
#[non_exhaustive]
pub enum ContentLabellingRefusal {
    /// Size, weight, or a nested-term identity collision.
    Lowering(LoweringRefusal),
    /// Width or engine work limit.
    Engine(Refusal),
}

impl fmt::Display for ContentLabellingRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Lowering(cause) => cause.fmt(f),
            Self::Engine(refusal) => {
                write!(
                    f,
                    "the GTS labelling refused the fold (code {})",
                    refusal.code()
                )
            }
        }
    }
}

thin_rust_error::error_sources!(ContentLabellingRefusal, Lowering);

impl thin_rust_error::StructuredError for ContentLabellingRefusal {
    thin_rust_error::error_visit! {
        Lowering(cause) => "gts-v2-content-lowering-refusal" { "cause" => Cause(cause) },
        Engine(cause) => "gts-v2-content-engine-refusal" { "cause" => Cause(cause) },
    }
}

/// Digest, index comparisons, and canonical checks of a segment.
#[derive(Debug)]
#[non_exhaustive]
pub struct SegmentContentLabelling {
    /// The segment's ordinal in the input file.
    pub segment: u64,
    /// The digest or its labelling refusal. The digest is absent when the
    /// segment has no fold or its fold has a held item.
    pub content_digest: Result<Option<[u8; 32]>, ContentLabellingRefusal>,
    /// Digest and statistics comparison for the eligible closing index.
    pub closing_index: Option<ClosingIndexLabelling>,
    /// The canonical form check on this own fold.
    pub canonical: SegmentCanonicalCheck,
}

/// The closing index's comparisons against its segment's own fold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ClosingIndexLabelling {
    /// File-relative byte offset of the index.
    pub offset: usize,
    /// Counts and predicate row totals match the own fold and its written rows.
    pub statistics_match: bool,
    /// The claimed optional digest matches the own fold.
    pub content_digest_matches: bool,
}

/// The canonical results of the segment-own folds and the file fold.
#[derive(Debug)]
#[non_exhaustive]
pub struct ReadContentLabelling {
    /// Observed segments in file order.
    pub segments: Vec<SegmentContentLabelling>,
    /// Labelling of the file fold, absent if the read produced no fold.
    pub file: Result<Option<ContentLabelling>, ContentLabellingRefusal>,
}

impl SegmentContentLabelling {
    const fn without_fold(segment: u64, claimed: bool, read_failed: bool) -> Self {
        Self {
            segment,
            content_digest: Ok(None),
            closing_index: None,
            canonical: SegmentCanonicalCheck::without_fold(claimed, read_failed),
        }
    }
}

/// A labelling operation could not return a result for the read.
#[derive(Debug)]
#[non_exhaustive]
pub enum ReadLabellingError {
    /// Isolating a readable segment failed.
    Segment(ReadError),
    /// The labeller could not read or store the folded input.
    Labeller(ViewError<io::Error>),
    /// Comparing canonical labels could not complete.
    CanonicalLabels(io::Error),
    /// Comparing the canonical structure could not complete.
    CanonicalStructure(io::Error),
    /// The reference encoder or the storage comparison failed.
    CanonicalStorage(io::Error),
    /// The report could not reserve storage for the segment results.
    Resource(TryReserveError),
    /// The input had no fold to label.
    MissingFold,
    /// A debit of the labelling credit failed or the caller's signal was
    /// observed during the run of the named stage; the read has no result.
    Stopped(ReadStop),
}

impl fmt::Display for ReadLabellingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Segment(error) => error.fmt(f),
            Self::Labeller(error) => error.fmt(f),
            Self::CanonicalLabels(error) => error.fmt(f),
            Self::CanonicalStructure(error) => error.fmt(f),
            Self::CanonicalStorage(error) => error.fmt(f),
            Self::Resource(error) => {
                write!(f, "could not reserve segment labelling results ({error})")
            }
            Self::MissingFold => f.write_str("the GTS read has no fold to label"),
            Self::Stopped(stop) => stop.fmt(f),
        }
    }
}

impl std::error::Error for ReadLabellingError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Segment(error) => Some(error),
            Self::Labeller(error) => Some(error),
            Self::CanonicalLabels(error) => Some(error),
            Self::CanonicalStructure(error) => Some(error),
            Self::CanonicalStorage(error) => Some(error),
            Self::Resource(error) => Some(error),
            Self::MissingFold | Self::Stopped(_) => None,
        }
    }
}

impl thin_rust_error::StructuredError for ReadLabellingError {
    thin_rust_error::error_visit! {
        Segment(cause) => "gts-v2-read-labelling-segment" { "cause" => Cause(cause) },
        Labeller(cause) => "gts-v2-read-labelling-engine" { "cause" => Cause(cause) },
        CanonicalLabels(cause) => "gts-v2-canonical-labels-check" { "cause" => Cause(cause) },
        CanonicalStructure(cause) => "gts-v2-canonical-structure-check" { "cause" => Cause(cause) },
        CanonicalStorage(cause) => "gts-v2-canonical-storage-check" { "cause" => Cause(cause) },
        Resource(cause) => "gts-v2-read-labelling-resource" { "cause" => Cause(cause) },
        MissingFold => "gts-v2-read-labelling-missing-fold" {},
        Stopped(stop) => "gts-v2-read-labelling-stopped" { "stop" => Cause(stop) },
    }
}

impl ContentLabelling {
    /// Encoded canonical lines in delivery order.
    #[must_use]
    pub fn canonical_lines(&self) -> &[Box<[u8]>] {
        &self.canonical_lines
    }

    /// Placements by node index in the admitted set.
    #[must_use]
    pub fn placements(&self) -> &[Placement] {
        &self.placements
    }

    /// The structural statistics of the labelling.
    #[must_use]
    pub const fn statistics(&self) -> &StatisticsRecord {
        &self.statistics
    }

    pub(super) fn index_counts(&self) -> [u64; 3] {
        let rdf_lines = self
            .canonical_lines
            .iter()
            .filter(|line| line.first() != Some(&(Kind::Record as u8)))
            .count();
        index_counts(&self.lines, rdf_lines)
    }

    pub(super) const fn positioned(&self) -> PositionedLines<'_> {
        PositionedLines {
            lines: &self.lines,
            placements: self.placements.as_slice(),
        }
    }
}

fn index_counts(lines: &LineSet, rdf_lines: usize) -> [u64; 3] {
    let nodes = lines.blank_nodes();
    let blank_nodes = (0..nodes)
        .filter(|&index| lines.source(index).first() == Some(&0x82))
        .count();
    // Every lowered term node has exactly one nested-term record.
    let records = lines.len() - rdf_lines - (nodes - blank_nodes);
    [rdf_lines as u64, records as u64, blank_nodes as u64]
}

pub(super) struct PositionedLines<'a> {
    lines: &'a LineSet,
    placements: &'a [Placement],
}

impl<'a> PositionedLines<'a> {
    pub(super) fn blank_positions<K: Eq + core::hash::Hash>(
        self,
        mut key: impl FnMut(u64, &'a [u8]) -> io::Result<K>,
    ) -> io::Result<FastMap<K, u64>> {
        let mut result = FastMap::default();
        for (node, placement) in self.placements.iter().enumerate() {
            let source = self.lines.source(node);
            // Blank sources are CBOR pairs. Term-node sources start with an array of one.
            if source.first() == Some(&0x82) {
                let mut fields = Fields::new(source);
                let (ordinal, label) = (|| {
                    fields.record(2)?;
                    let ordinal = fields.uint()?;
                    let label = fields.bytes()?;
                    fields.finish()?;
                    Ok::<_, super::WireError>((ordinal, label))
                })()
                .map_err(io::Error::other)?;
                result.try_reserve(1).map_err(io::Error::other)?;
                result.insert(key(ordinal, label)?, placement.position);
            }
        }
        Ok(result)
    }
}

/// Writer evidence without ownership of expanded canonical line encodings.
pub(crate) struct CompactContent {
    fold: FoldDigest,
    pub(crate) content_digest: Option<[u8; 32]>,
}

impl CompactContent {
    fn new(fold: FoldDigest, held: bool) -> Self {
        let content_digest = (!held).then_some(fold.digest);
        Self {
            fold,
            content_digest,
        }
    }

    pub(super) fn index_counts(&self) -> [u64; 3] {
        index_counts(&self.fold.lines, self.fold.non_record_lines)
    }

    pub(super) const fn positioned(&self) -> PositionedLines<'_> {
        PositionedLines {
            lines: &self.fold.lines,
            placements: self.fold.placements.as_slice(),
        }
    }
}

impl<'a> RdfGraph<'a> {
    /// Label the segments' own folds in file order, then label the file fold.
    ///
    /// Each own fold resolves terms and references within its original
    /// segment only. It uses ordinal zero for blank sources. All folds share
    /// the weight account. If the item budget stopped the read, reports the
    /// observed segments with no digests and leaves the account untouched.
    /// Use the original read result.
    ///
    /// # Errors
    /// Returns a replay, storage, or non-refusal labelling failure.
    pub fn label_read(
        &self,
        limit: Limit,
        capacity: &mut LabellingCapacity<'_>,
    ) -> Result<ReadContentLabelling, ReadLabellingError> {
        self.label_read_with_marks(limit, capacity, None)
    }
    pub(super) fn label_read_with_marks(
        &self,
        limit: Limit,
        capacity: &mut LabellingCapacity<'_>,
        marks: Option<super::MarkLimits>,
    ) -> Result<ReadContentLabelling, ReadLabellingError> {
        let mut segments = Vec::new();
        segments
            .try_reserve_exact(self.segment_durability.len() + self.skipped_segments.len())
            .map_err(ReadLabellingError::Resource)?;
        let file = if self.labelling_size().is_some() {
            let marked = if marks.is_some() {
                self.marked_folds().map_err(ReadLabellingError::Segment)?
            } else {
                super::read::MarkedFolds::default()
            };
            let walk = |ordinal: Option<u64>| {
                if ordinal.map_or_else(
                    || marked.any(),
                    |n| {
                        marked.any()
                            && marked.covers(
                                n,
                                self.frame_wire
                                    .binary_search_by_key(&n, |frame| frame.segment)
                                    .is_ok(),
                            )
                    },
                ) {
                    let limits = marks.unwrap_or_default();
                    (
                        Limit::new(limits.labelling_units),
                        limits.labelled_lines,
                        limits.labelled_bytes,
                    )
                } else {
                    (limit, u64::MAX, u64::MAX)
                }
            };
            self.label_read_folds(walk, capacity, &mut segments)?
                .map(Some)
        } else {
            let mut claims = self.claimed_segments.iter().copied().peekable();
            segments.extend(self.segment_durability.iter().map(|segment| {
                let claimed = claims.next_if_eq(&segment.segment).is_some();
                SegmentContentLabelling::without_fold(
                    segment.segment,
                    claimed,
                    self.source_read_failure().is_some(),
                )
            }));
            Ok(None)
        };
        if !self.skipped_segments.is_empty() {
            segments.extend(self.skipped_segments.iter().map(|segment| {
                SegmentContentLabelling::without_fold(segment.ordinal, false, false)
            }));
            segments.sort_unstable_by_key(|segment| segment.segment);
        }
        Ok(ReadContentLabelling { segments, file })
    }

    fn label_read_folds(
        &self,
        walk: impl Fn(Option<u64>) -> (Limit, u64, u64),
        capacity: &mut LabellingCapacity<'_>,
        segments: &mut Vec<SegmentContentLabelling>,
    ) -> Result<Result<ContentLabelling, ContentLabellingRefusal>, ReadLabellingError> {
        // The own-fold run of each segment that claims the canonical form is
        // charged again at the canonical check, after the labelling of the
        // file: the run is a function of the labelled set, so its charge is
        // the one the first run spent.
        let mut checks = Vec::new();
        self.for_segment_folds(None, |segment, fold| {
            let before = capacity.remaining_credit();
            let (walk, lines, weight) = walk(Some(segment.ordinal));
            let labelled = read_labelling(
                capacity.with_input_limits(lines, weight, |capacity| {
                    fold.label_scoped(walk, capacity, Some(0))
                }),
                StageTag::OwnFoldLabelling,
            )?;
            if let (true, Some(before), Some(after)) =
                (fold.canonical_claim, before, capacity.remaining_credit())
            {
                checks
                    .try_reserve(1)
                    .map_err(ReadLabellingError::Resource)?;
                checks.push(before - after);
            }
            let closing_index = labelled.as_ref().ok().and_then(|result| {
                let (offset, check) = fold.own_closing_index()?;
                let (statistics_match, content_digest_matches) =
                    check.compare(result.index_counts(), result.content_digest);
                Some(ClosingIndexLabelling {
                    offset,
                    statistics_match,
                    content_digest_matches,
                })
            });
            segments.push(SegmentContentLabelling {
                segment: segment.ordinal,
                canonical: SegmentCanonicalCheck::from_levels(
                    fold,
                    check_structure::check_structure(
                        fold,
                        labelled.as_ref().ok(),
                        segment.input(self).ok_or(ReadLabellingError::MissingFold)?,
                    )
                    .map_err(ReadLabellingError::CanonicalStructure)?,
                    check_labels::check(fold, labelled.as_ref().ok())
                        .map_err(ReadLabellingError::CanonicalLabels)?,
                ),
                content_digest: labelled.map(|result| result.content_digest),
                closing_index,
            });
            Ok(())
        })?;
        let (walk, lines, weight) = walk(None);
        let file = read_labelling(
            capacity
                .with_input_limits(lines, weight, |capacity| self.label_content(walk, capacity)),
            StageTag::FoldLabelling,
        )?;
        for units in checks {
            match capacity.charge_repeat::<io::Error>(units) {
                Ok(()) => {}
                Err(ViewError::Exhausted) => {
                    return Err(ReadLabellingError::Stopped(ReadStop::budget(
                        StageTag::CanonicalCheck,
                    )));
                }
                Err(ViewError::Stopped) => {
                    return Err(ReadLabellingError::Stopped(ReadStop::cancelled(Some(
                        StageTag::CanonicalCheck,
                    ))));
                }
                Err(error) => return Err(ReadLabellingError::Labeller(error)),
            }
        }
        Ok(file)
    }

    pub(super) fn label_for_compaction(
        &self,
        limit: Limit,
        capacity: &mut LabellingCapacity<'_>,
    ) -> Result<Result<CompactContent, ContentLabellingRefusal>, ReadLabellingError> {
        if !self.has_single_unreplayed_fold() {
            self.charge_own_folds(limit, capacity, None)?;
        }
        read_labelling(
            self.digest_scoped(limit, capacity, None),
            StageTag::ConverterCompaction,
        )
    }

    pub(super) fn label_segment_for_compaction(
        &self,
        ordinal: u64,
        fold: &Self,
        limit: Limit,
        capacity: &mut LabellingCapacity<'_>,
    ) -> Result<Result<CompactContent, ContentLabellingRefusal>, ReadLabellingError> {
        self.charge_own_folds(limit, capacity, Some(ordinal))?;
        read_labelling(
            fold.digest_scoped(limit, capacity, Some(0)),
            StageTag::ConverterCompaction,
        )
    }

    fn charge_own_folds(
        &self,
        limit: Limit,
        capacity: &mut LabellingCapacity<'_>,
        before: Option<u64>,
    ) -> Result<(), ReadLabellingError> {
        self.for_segment_folds(before, |_, fold| {
            // Replay or engine failures stop compaction. An individual fold's
            // typed labelling refusal does not replace the file fold's outcome.
            let _ = read_labelling(
                fold.digest_scoped(limit, capacity, Some(0)),
                StageTag::ConverterLabelling,
            )?;
            Ok(())
        })
    }

    fn digest_scoped(
        &self,
        limit: Limit,
        capacity: &mut LabellingCapacity<'_>,
        ordinal: Option<u64>,
    ) -> Result<Option<CompactContent>, ViewError<io::Error>> {
        let Some(limits) = self.scoped_limits(limit) else {
            return Ok(None);
        };
        let records = content_records(&self.rdf, &self.references, self.blob_set.iter());
        let fold = digest_fold(
            self.rdf.lines().map(fold_line),
            records,
            |index| {
                fold_term(&self.rdf, index, |_, segment, label| {
                    (ordinal.unwrap_or(segment), label)
                })
            },
            limits,
            capacity,
        )?;
        Ok(Some(CompactContent::new(fold, self.held_content())))
    }

    fn for_segment_folds(
        &self,
        before: Option<u64>,
        mut visit: impl FnMut(&OwnSegment<'a>, &Self) -> Result<(), ReadLabellingError>,
    ) -> Result<(), ReadLabellingError> {
        for segment in self
            .own_segments()
            .take_while(|segment| before.is_none_or(|end| segment.ordinal < end))
        {
            let fold = segment.fold(self).map_err(ReadLabellingError::Segment)?;
            visit(segment, &fold)?;
        }
        Ok(())
    }

    /// Label the file fold, including the content hidden by suppression.
    /// An item-capacity refusal withholds the fold and returns `None`.
    /// A held row, binding or entry withholds the digest while the readable
    /// lines and records still participate in labelling.
    /// The size and held-item findings describe the read. Use this method
    /// with the original fold, before changing its public contents.
    ///
    /// # Errors
    /// Returns the first labelling refusal or a storage or encoding failure.
    pub fn label_content(
        &self,
        limit: Limit,
        capacity: &mut LabellingCapacity<'_>,
    ) -> Result<Option<ContentLabelling>, ViewError<io::Error>> {
        self.label_scoped(limit, capacity, None)
    }

    fn label_scoped(
        &self,
        limit: Limit,
        capacity: &mut LabellingCapacity<'_>,
        ordinal: Option<u64>,
    ) -> Result<Option<ContentLabelling>, ViewError<io::Error>> {
        let Some(limits) = self.scoped_limits(limit) else {
            return Ok(None);
        };
        let records = content_records(&self.rdf, &self.references, self.blob_set.iter());
        let mut result = label_rdf(&self.rdf, records, limits, capacity, |_, segment, label| {
            (ordinal.unwrap_or(segment), label)
        })?;
        if self.held_content() {
            result.content_digest = None;
        }
        Ok(Some(result))
    }

    fn scoped_limits(&self, limit: Limit) -> Option<FoldLabelling> {
        Some(FoldLabelling {
            size: self.labelling_size()?,
            annotation_width: self.rdf.annotation_width_exceeded(),
            limit,
        })
    }

    fn held_content(&self) -> bool {
        self.rdf.has_held_rows()
            || self
                .reference_findings
                .iter()
                .any(|finding| finding.opaque_term)
    }
}

#[cfg(test)]
pub(super) fn inspect_fold(
    graph: &RdfGraph<'_>,
    capacity: super::ReadLabellingLimits,
    hashed: impl FnMut(&[u8], [u8; 32]),
) -> purrdf_core::canonical_labelling::reference::FoldInspection {
    let limits = graph.scoped_limits(Limit::ENGINE).unwrap();
    purrdf_core::canonical_labelling::reference::inspect_fold(
        graph.rdf.lines().map(fold_line),
        content_records(&graph.rdf, &graph.references, graph.blob_set.iter()),
        |index| fold_term(&graph.rdf, index, |_, segment, label| (segment, label)),
        limits,
        capacity.lines_per_fold,
        capacity.bytes_per_read,
        hashed,
    )
    .unwrap()
}

fn content_records<'a>(
    rdf: &'a RdfFold,
    references: &'a ReferenceFold,
    blobs: impl Iterator<Item = &'a BlobEntry<'a>> + Clone,
) -> impl Iterator<Item = Record<'a>> + Clone {
    references
        .bindings
        .iter()
        .map(Record::Binding)
        .chain(
            references
                .suppressions
                .iter()
                .map(|claim| Record::Suppression(&claim.entry)),
        )
        .chain(blobs.map(Record::Blob))
        .chain(
            rdf.values()
                .iter()
                .map(|(literal, value)| Record::Value(*literal, value)),
        )
}

pub(super) fn label_constructed_content<'a>(
    rdf: &'a RdfFold,
    references: &'a ReferenceFold,
    blobs: impl Iterator<Item = &'a BlobEntry<'a>> + Clone,
    size: u128,
    limit: Limit,
    capacity: &mut LabellingCapacity<'_>,
) -> Result<ContentLabelling, ViewError<io::Error>> {
    label_rdf(
        rdf,
        content_records(rdf, references, blobs),
        FoldLabelling {
            size,
            annotation_width: rdf.annotation_width_exceeded(),
            limit,
        },
        capacity,
        |_, scope, label| (scope, label),
    )
}

pub(super) fn digest_constructed_content<'a>(
    rdf: &'a RdfFold,
    references: &'a ReferenceFold,
    blobs: impl Iterator<Item = &'a BlobEntry<'a>> + Clone,
    size: u128,
    limit: Limit,
    capacity: &mut LabellingCapacity<'_>,
) -> Result<CompactContent, ViewError<io::Error>> {
    let fold = digest_fold(
        rdf.lines().map(fold_line),
        content_records(rdf, references, blobs),
        |index| fold_term(rdf, index, |_, scope, label| (scope, label)),
        FoldLabelling {
            size,
            annotation_width: rdf.annotation_width_exceeded(),
            limit,
        },
        capacity,
    )?;
    Ok(CompactContent::new(fold, false))
}

#[derive(Clone, Copy)]
pub(super) enum BlankSource {
    /// The segment writer emits import term indices as eight-byte blank labels.
    Writer,
    /// The selected P3 run already supplies scoped source identifiers to L1.
    SourceRun,
}

/// The labelling size of a constructed fold: its lines, typed values and
/// triple terms that nest another triple term as their object.
fn constructed_size(fold: &RdfFold) -> u128 {
    let nested = fold
        .terms()
        .filter(|term| {
            matches!(term, Term::Triple([_, _, object])
                if matches!(fold.term(*object), Some(Term::Triple(_))))
        })
        .count();
    fold.lines().count() as u128 + fold.values().len() as u128 + nested as u128
}

/// Label the fold of a segment written term by term, with the blob
/// declarations it carries. Blank nodes keep the labels the segment wrote.
pub(super) fn label_written_segment(
    fold: &RdfFold,
    blobs: &[BlobEntry<'_>],
    limit: Limit,
    capacity: &mut LabellingCapacity<'_>,
) -> Result<ContentLabelling, ViewError<io::Error>> {
    let declarations: u128 = blobs
        .iter()
        .map(|blob| blob.media_types.len().max(1) as u128)
        .sum();
    label_constructed_content(
        fold,
        &ReferenceFold::default(),
        blobs.iter(),
        constructed_size(fold) + declarations,
        limit,
        capacity,
    )
}

pub(super) fn label_constructed_rdf(
    fold: &RdfFold,
    sources: BlankSource,
    limit: Limit,
    capacity: &mut LabellingCapacity<'_>,
) -> Result<ContentLabelling, ViewError<io::Error>> {
    let mut labels = Vec::new();
    let size = constructed_size(fold);
    for (index, term) in fold.terms().enumerate() {
        if matches!(term, Term::Blank { .. }) && matches!(sources, BlankSource::Writer) {
            labels
                .try_reserve(1)
                .map_err(io::Error::other)
                .map_err(ViewError::Read)?;
            labels.push((index, (index as u64).to_be_bytes()));
        }
    }
    label_rdf(
        fold,
        fold.values()
            .iter()
            .map(|(id, value)| Record::Value(*id, value)),
        FoldLabelling {
            size,
            annotation_width: fold.annotation_width_exceeded(),
            limit,
        },
        capacity,
        |index, ordinal, label| {
            if matches!(sources, BlankSource::SourceRun) {
                return (ordinal, label);
            }
            let position = labels
                .binary_search_by_key(&index, |(id, _)| *id)
                .expect("every written blank term was assigned a label");
            (0, &labels[position].1)
        },
    )
}

fn label_rdf<'a>(
    fold: &'a RdfFold,
    records: impl Iterator<Item = Record<'a>> + Clone,
    limits: FoldLabelling,
    capacity: &mut LabellingCapacity<'_>,
    blank: impl Fn(usize, u64, &'a [u8]) -> (u64, &'a [u8]),
) -> Result<ContentLabelling, ViewError<io::Error>> {
    let (lines, labelled) = label_fold(
        fold.lines().map(fold_line),
        records,
        |index| fold_term(fold, index, &blank),
        limits,
        capacity,
    )?;
    Ok(ContentLabelling {
        lines,
        canonical_lines: labelled.lines,
        placements: labelled.placements,
        statistics: labelled.record,
        content_digest: Some(labelled.digest),
    })
}

fn read_labelling<T>(
    labelled: Result<Option<T>, ViewError<io::Error>>,
    stage: StageTag,
) -> Result<Result<T, ContentLabellingRefusal>, ReadLabellingError> {
    match labelled {
        Ok(Some(result)) => Ok(Ok(result)),
        Ok(None) => Err(ReadLabellingError::MissingFold),
        Err(ViewError::Lowering(refusal)) => Ok(Err(ContentLabellingRefusal::Lowering(refusal))),
        Err(ViewError::Refused(refusal @ (Refusal::Width { .. } | Refusal::Limit { .. }))) => {
            Ok(Err(ContentLabellingRefusal::Engine(refusal)))
        }
        Err(ViewError::Exhausted) => Err(ReadLabellingError::Stopped(ReadStop::budget(stage))),
        Err(ViewError::Stopped) => Err(ReadLabellingError::Stopped(ReadStop::cancelled(Some(
            stage,
        )))),
        Err(error) => Err(ReadLabellingError::Labeller(error)),
    }
}

fn fold_line(line: Line) -> FoldLine {
    match line {
        Line::Quad(terms, graph) => {
            FoldLine::Quad(terms.map(TermId::index), graph.map(TermId::index))
        }
        Line::ReifierBinding(terms, graph) => {
            FoldLine::ReifierBinding(terms.map(TermId::index), graph.map(TermId::index))
        }
        Line::Annotation(terms, count, graph) => FoldLine::Annotation(
            terms.map(TermId::index),
            count.get(),
            graph.map(TermId::index),
        ),
        Line::EmptyGraph(graph) => FoldLine::EmptyGraph(graph.index()),
    }
}

fn fold_term<'a>(
    fold: &'a RdfFold,
    index: usize,
    blank: impl Fn(usize, u64, &'a [u8]) -> (u64, &'a [u8]),
) -> Option<FoldTerm<'a>> {
    Some(match fold.term(TermId::from_index(index))? {
        Term::Iri(iri) => FoldTerm::Iri(iri),
        Term::Blank { segment, label } => {
            let (ordinal, label) = blank(index, *segment, label);
            FoldTerm::Blank { ordinal, label }
        }
        Term::Typed { lexical, datatype } => {
            let Term::Iri(datatype) = fold.term(*datatype)? else {
                return None;
            };
            FoldTerm::Literal {
                lexical,
                datatype,
                language: None,
                direction: None,
            }
        }
        Term::Language {
            lexical,
            language,
            direction,
        } => {
            let direction = direction.map(|direction| match direction {
                LiteralDirection::LeftToRight => Direction::Ltr,
                LiteralDirection::RightToLeft => Direction::Rtl,
            });
            let datatype = if direction.is_some() {
                rdf::DIR_LANG_STRING
            } else {
                rdf::LANG_STRING
            };
            FoldTerm::Literal {
                lexical,
                datatype,
                language: Some(language),
                direction,
            }
        }
        Term::Triple(terms) => FoldTerm::Triple(terms.map(TermId::index)),
    })
}

enum Record<'a> {
    Binding(&'a Binding<ResolvedLeaf>),
    Suppression(&'a Suppression<ResolvedLeaf>),
    Blob(&'a BlobEntry<'a>),
    Value(TermId, &'a LiteralValue),
}

type RecordError = ViewError<io::Error>;

fn wire<T>(result: io::Result<T>) -> Result<T, RecordError> {
    result.map_err(ViewError::Read)
}

impl FoldRecord for Record<'_> {
    type Error = io::Error;

    fn encode(
        &self,
        payload: &mut dyn Write,
        mut term: impl FnMut(usize) -> Result<(), RecordError>,
    ) -> Result<(), RecordError> {
        match self {
            Self::Binding(binding) => {
                wire(payload.write_all(&[0x82, 1, 0x82]))?;
                binding_slots(payload, binding, &mut term)
            }
            Self::Suppression(entry) => {
                wire(payload.write_all(&[0x82, 2]))?;
                suppression(payload, entry, &mut term)
            }
            Self::Blob(blob) => {
                let presence = if blob.present { 1 } else { 2 };
                wire(payload.write_all(&[0x82, 3, 0x84, presence]))?;
                wire(write_blob_name(payload, &blob.name.digest))?;
                wire(head::write_head(payload, head::UNSIGNED, blob.name.length))?;
                wire(head::write_head(
                    payload,
                    head::ARRAY,
                    blob.media_types.len() as u64,
                ))?;
                for media in &blob.media_types {
                    wire(write_text(payload, media))?;
                }
                Ok(())
            }
            Self::Value(literal, value) => {
                let kind = match value {
                    LiteralValue::Boolean(_) => 1,
                    LiteralValue::Unsigned(_) => 2,
                    LiteralValue::Integer(_) => 3,
                    LiteralValue::Time(..) => 4,
                    LiteralValue::Octets(_) => 5,
                };
                wire(payload.write_all(&[0x82, 4, 0x82, kind, 0x81, 1]))?;
                term(literal.index())
            }
        }
    }
}

fn binding_slots(
    output: &mut dyn Write,
    binding: &Binding<ResolvedLeaf>,
    term: &mut impl FnMut(usize) -> Result<(), RecordError>,
) -> Result<(), RecordError> {
    slot(output, &binding.term, term)?;
    wire(write_referent(output, &binding.referent))
}

fn suppression(
    output: &mut dyn Write,
    entry: &Suppression<ResolvedLeaf>,
    term: &mut impl FnMut(usize) -> Result<(), RecordError>,
) -> Result<(), RecordError> {
    let kind = entry.kind() as u8;
    match entry {
        Suppression::Term(leaf) | Suppression::Reifier(leaf) | Suppression::Graph(leaf) => {
            wire(output.write_all(&[0x82, kind]))?;
            slot(output, leaf, term)
        }
        Suppression::Quad(terms, graph) | Suppression::Annotation(terms, graph) => {
            wire(output.write_all(&[0x85, kind]))?;
            statement_slots(output, terms, graph.as_ref(), term)
        }
        Suppression::ReifierBinding(terms, graph) => {
            wire(output.write_all(&[0x84, kind]))?;
            statement_slots(output, terms, graph.as_ref(), term)
        }
        Suppression::Blob(digest) => {
            wire(output.write_all(&[0x82, kind]))?;
            wire(write_blob_name(output, digest))
        }
        Suppression::Binding(binding) => {
            wire(output.write_all(&[0x83, kind]))?;
            binding_slots(output, binding, term)
        }
    }
}

fn statement_slots(
    output: &mut dyn Write,
    terms: &[ResolvedLeaf],
    graph: Option<&ResolvedLeaf>,
    term: &mut impl FnMut(usize) -> Result<(), RecordError>,
) -> Result<(), RecordError> {
    for leaf in terms {
        slot(output, leaf, term)?;
    }
    if let Some(graph) = graph {
        wire(output.write_all(&[0x82, 2]))?;
        slot(output, graph, term)
    } else {
        wire(output.write_all(&[0x81, 1]))
    }
}

fn slot(
    output: &mut dyn Write,
    leaf: &ResolvedLeaf,
    term: &mut impl FnMut(usize) -> Result<(), RecordError>,
) -> Result<(), RecordError> {
    leaf.visit(
        |node| match node {
            LeafNode::Term(id) => {
                wire(output.write_all(&[0x81, 1]))?;
                term(id.index())
            }
            LeafNode::Blank { frame, label } => {
                wire(output.write_all(&[0x83, 2]))?;
                wire(write_bytes(output, frame))?;
                wire(write_bytes(output, label))
            }
            LeafNode::Triple => wire(output.write_all(&[0x84, 3])),
        },
        |error| ViewError::Read(io::Error::other(error)),
    )
}
