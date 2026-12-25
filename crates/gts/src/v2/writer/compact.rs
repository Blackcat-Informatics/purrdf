// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::borrow::Cow;
use std::io::{self, Write};

use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};
use purrdf_lex::allocation::try_boxed;

use crate::FastMap;
use crate::v2::canonical::{CompactContent, PackRegion, digest_constructed_content};
use crate::v2::parity::Recorder;
use crate::v2::read::blob::media_type_order;
use crate::v2::{
    BlobEntry, CanonicalForm, ContentError, ContentLabelling, ContentLabellingRefusal, FileEnd,
    Profile, RdfFold, RdfGraph, ReadFailure, ReadLabellingError, RebuildState, ReferenceFold,
    ValueName,
};

use super::dictionary::{Dictionary, constructed_term_size};
use super::index::IndexObservations;
use super::packs::{write_blobs, write_values};
use super::rdf::BlankLabel;
use super::references::ReferenceRecords;
use super::{
    CANONICAL_LEVEL, Digest, FrameCompression, SegmentDeclaration, SegmentWriteError, SegmentWriter,
};

/// The outcome and coverage of the source read used for compaction.
#[derive(Debug)]
#[non_exhaustive]
pub struct Compaction<W> {
    /// Whether a canonical file could be written.
    pub outcome: CompactionOutcome<W>,
    /// Items or regions omitted from the source read.
    pub left_out: u64,
    /// The source's end relative to valid commits.
    pub end: FileEnd,
}

/// The result of attempting to compact a file fold or a segment's own fold.
#[derive(Debug)]
#[non_exhaustive]
pub enum CompactionOutcome<W> {
    /// The sink containing the canonical file.
    Written(W),
    /// The first condition that prevented compaction. The sink received no bytes.
    Stopped(CompactionStop),
}

/// A source fold cannot produce a canonical file.
#[derive(Debug)]
#[non_exhaustive]
pub enum CompactionStop {
    /// A terms frame exceeded the total formed-byte capacity.
    TotalFormed {
        /// File offset of the first refused frame in the selected fold.
        offset: usize,
        /// Requested formed bytes.
        total: u64,
    },
    /// A held RDF row or reference withholds the fold's content digest.
    OpaqueTerm,
    /// The fold's canonical labelling was refused.
    Labelling(ContentLabellingRefusal),
    /// A present blob had a declaration refused by total rebuild capacity.
    TotalRebuilt {
        /// The selected blob name.
        name: ValueName,
        /// The refused declaration, whose length can differ.
        declaration: ValueName,
        /// Requested rebuilt bytes.
        count: u64,
    },
    /// No declaration of a present blob has all of its units.
    MissingChunk(ValueName),
    /// A present blob's length disagrees with its verified bytes or units.
    BlobLength(ValueName),
    /// A present blob's declared digest disagrees with its rebuilt bytes.
    BlobDigest(ValueName),
}

impl thin_rust_error::StructuredError for CompactionStop {
    thin_rust_error::error_visit! {
        TotalFormed {offset,total} => "gts-v2-compaction-total-formed" {
            "offset" => ByteCount(*offset as u128), "total" => ByteCount(u128::from(*total)),
        },
        OpaqueTerm => "gts-v2-compaction-opaque-term" {},
        TotalRebuilt {name,declaration,count} => "gts-v2-compaction-total-rebuilt" {
            "name" => Record(name), "declaration" => Record(declaration), "count" => ByteCount(u128::from(*count)),
        },
        MissingChunk(name) => "gts-v2-compaction-missing-chunk" { "name" => Record(name) },
        BlobLength(name) => "gts-v2-compaction-blob-length" { "name" => Record(name) },
        BlobDigest(name) => "gts-v2-compaction-blob-digest" { "name" => Record(name) },
        Labelling(cause) => "gts-v2-compaction-labelling" { "cause" => Cause(cause) },
    }
}

/// Compact the fold of a whole-file read as GTS v2 canonical form 1.
///
/// The returned coverage applies to the source. Hidden statements and blob
/// declarations remain in the compacted content. The native zstd encoder
/// supplies stored bytes. Use the original whole-read fold, its labelling
/// limit and a fresh weight account. When the sole walked segment covers the
/// entire file without omissions or recovery, the shared fold is labelled once.
/// Otherwise the segments' own folds charge the account before the file fold.
/// The optional profile code is declared in the output header. A distribution
/// refuses an oversized frame instead of writing it.
/// # Errors
/// Rejects a source outside registry 3 before writing. Returns a
/// labelling, allocation, range, distribution size or sink
/// failure. A sink can contain a partial segment when writing fails.
pub fn compact<W: Write>(
    graph: &RdfGraph<'_>,
    profile: Option<Profile>,
    limit: Limit,
    capacity: &mut LabellingCapacity<'_>,
    sink: W,
) -> Result<Compaction<W>, SegmentWriteError> {
    let compression = FrameCompression::level(CANONICAL_LEVEL).map_err(io::Error::other)?;
    compact_with(graph, profile, compression, limit, capacity, sink)
}

/// Compact the fold of a whole-file read as GTS v2 canonical form 1, storing
/// each payload with the given compression.
///
/// The compression is a storage choice: every level reads to the same fold
/// and the same content identities. [`compact`] is this function at the
/// canonical default level.
///
/// # Errors
/// Returns the same failures as [`compact`].
pub fn compact_with<W: Write>(
    graph: &RdfGraph<'_>,
    profile: Option<Profile>,
    compression: FrameCompression,
    limit: Limit,
    capacity: &mut LabellingCapacity<'_>,
    sink: W,
) -> Result<Compaction<W>, SegmentWriteError> {
    compact_fold(graph, graph, profile, None, compression, sink, || {
        graph
            .label_for_compaction(limit, capacity)
            .map_err(compaction_error)
    })
}

/// A blob declaration for [`write_canonical_segment`].
///
/// A stored blob is named by its own bytes, so a declaration cannot pair a
/// name with bytes it does not match. A declared blob names bytes the segment
/// does not carry.
#[derive(Clone, Debug)]
pub struct CanonicalBlob<'a> {
    name: ValueName,
    bytes: Option<&'a [u8]>,
    media_types: Vec<Cow<'a, str>>,
}

impl<'a> CanonicalBlob<'a> {
    /// Declare a blob stored in full, named by its bytes.
    ///
    /// The media types are sorted and deduplicated when the segment is written.
    #[must_use]
    pub fn stored(bytes: &'a [u8], media_types: Vec<Cow<'a, str>>) -> Self {
        Self {
            name: ValueName::of(bytes),
            bytes: Some(bytes),
            media_types,
        }
    }

    /// Declare a blob the segment names without carrying its bytes.
    #[must_use]
    pub fn declared(name: ValueName, media_types: Vec<Cow<'a, str>>) -> Self {
        Self {
            name,
            bytes: None,
            media_types,
        }
    }
}

/// Write a canonical segment directly from a fold, its reference entries and
/// its blob declarations, with no intermediate segment and no read.
///
/// The fold is labelled once under `limit` and `capacity` and written with
/// `compression`. Blob declarations are written in digest order, so their
/// order in `blobs` does not change the bytes. A declared blob is written
/// without its bytes, as a read of a segment that names it without carrying it
/// would present it.
///
/// # Errors
/// Returns [`SegmentWriteError::DuplicateBlob`] when two declarations share a
/// digest, [`SegmentWriteError::IncompleteFold`] when the fold holds a row
/// awaiting its terms, and a labelling, allocation, range, or sink failure
/// otherwise. A sink can contain a partial segment when writing fails.
pub fn write_canonical_segment<W: Write>(
    fold: &RdfFold,
    references: &ReferenceFold,
    blobs: &[CanonicalBlob<'_>],
    compression: FrameCompression,
    limit: Limit,
    capacity: &mut LabellingCapacity<'_>,
    sink: W,
) -> Result<W, SegmentWriteError> {
    let mut entries = Vec::new();
    entries.try_reserve_exact(blobs.len())?;
    for blob in blobs {
        let mut media_types = Vec::new();
        media_types.try_reserve_exact(blob.media_types.len())?;
        media_types.extend(
            blob.media_types
                .iter()
                .map(|media| Cow::Borrowed(media.as_ref())),
        );
        media_types.sort_unstable_by(|a, b| media_type_order(a, b));
        media_types.dedup();
        entries.push((
            BlobEntry {
                name: blob.name,
                present: blob.bytes.is_some(),
                media_types,
            },
            blob.bytes,
        ));
    }
    entries.sort_unstable_by_key(|(entry, _)| (entry.name.digest, entry.name.length));
    if let Some(pair) = entries
        .windows(2)
        .find(|pair| pair[0].0.name.digest == pair[1].0.name.digest)
    {
        return Err(SegmentWriteError::DuplicateBlob(pair[0].0.name));
    }
    let mut declarations: Vec<(&BlobEntry<'_>, Option<&[u8]>)> = Vec::new();
    declarations.try_reserve_exact(entries.len())?;
    declarations.extend(entries.iter().map(|(entry, bytes)| (entry, *bytes)));
    let constructed = ConstructedCanonical {
        rdf: fold,
        references,
        blobs: &declarations,
    };
    let labelled = constructed.label(limit, capacity)?;
    write_canonical_parts(
        fold,
        references,
        &declarations,
        None,
        None,
        compression,
        sink,
        labelled,
    )
}

/// Compact one segment's own fold from a whole-file read.
///
/// Resolve references within the segment and label its blank nodes in local
/// scope. Earlier own folds charge the fresh weight account before the
/// selected segment. The returned coverage describes the original file read.
/// Returns `None` when that read has no own fold for the requested ordinal.
///
/// # Errors
/// Rejects a source outside registry 3 even when the selected segment
/// uses registry 3. Returns a replay, labelling, allocation, range, distribution size or
/// sink failure. A sink can contain a partial segment when writing fails.
pub fn compact_segment<W: Write>(
    graph: &RdfGraph<'_>,
    ordinal: u64,
    profile: Option<Profile>,
    limit: Limit,
    capacity: &mut LabellingCapacity<'_>,
    sink: W,
) -> Result<Option<Compaction<W>>, SegmentWriteError> {
    let Some(segment) = graph
        .own_segments()
        .find(|segment| segment.ordinal == ordinal)
    else {
        return Ok(None);
    };
    let fold = segment
        .fold(graph)
        .map_err(|error| compaction_error(ReadLabellingError::Segment(error)))?;
    let compression = FrameCompression::level(CANONICAL_LEVEL).map_err(io::Error::other)?;
    compact_fold(&fold, graph, profile, Some(0), compression, sink, || {
        graph
            .label_segment_for_compaction(ordinal, &fold, limit, capacity)
            .map_err(compaction_error)
    })
    .map(Some)
}

fn compaction_error(error: ReadLabellingError) -> SegmentWriteError {
    try_boxed(error).map_or_else(
        SegmentWriteError::Allocation,
        SegmentWriteError::SourceLabelling,
    )
}

impl SegmentWriteError {
    pub(in crate::v2) fn source_read(error: crate::v2::ReadError) -> Self {
        try_boxed(error).map_or_else(Self::Allocation, Self::SourceRead)
    }
}

fn compact_fold<W: Write>(
    graph: &RdfGraph<'_>,
    source: &RdfGraph<'_>,
    profile: Option<Profile>,
    blank_scope: Option<u64>,
    compression: FrameCompression,
    sink: W,
    label: impl FnOnce() -> Result<Result<CompactContent, ContentLabellingRefusal>, SegmentWriteError>,
) -> Result<Compaction<W>, SegmentWriteError> {
    use CompactionOutcome::{Stopped, Written};

    source
        .require_current_registry()
        .map_err(SegmentWriteError::source_read)?;
    let report = |outcome| Compaction {
        outcome,
        left_out: source.left_out,
        end: source.end,
    };
    for item in &graph.frame_failures {
        if let ReadFailure::Content(ContentError::FormedCapacity(total)) = item.failure {
            return Ok(report(Stopped(CompactionStop::TotalFormed {
                offset: item.offset,
                total,
            })));
        }
    }
    if graph.rdf.has_held_rows()
        || graph
            .reference_findings
            .iter()
            .any(|finding| finding.opaque_term)
    {
        return Ok(report(Stopped(CompactionStop::OpaqueTerm)));
    }
    if graph.labelling_size().is_none() {
        return Err(SegmentWriteError::IncompleteFold);
    }
    let labelled = match label()? {
        Ok(labelled) => labelled,
        Err(refusal) => return Ok(report(Stopped(CompactionStop::Labelling(refusal)))),
    };
    let blobs = match plan_blobs(graph)? {
        Ok(blobs) => blobs,
        Err(stop) => return Ok(report(Stopped(stop))),
    };
    if profile == Some(Profile::Files) {
        crate::v2::profile::files::authoring::validate(graph)?;
    }
    if profile == Some(Profile::Bundle) {
        crate::v2::read::bundle::validate_authoring(graph, source)?;
    }
    write_canonical_parts(
        &graph.rdf,
        &graph.references,
        &blobs,
        profile,
        blank_scope,
        compression,
        sink,
        labelled,
    )
    .map(|sink| report(Written(sink)))
}

#[expect(
    clippy::too_many_arguments,
    reason = "each caller supplies the fold, its declarations and every storage choice explicitly"
)]
fn write_canonical_parts<W: Write>(
    rdf: &RdfFold,
    references: &ReferenceFold,
    blobs: &[(&BlobEntry<'_>, Option<&[u8]>)],
    profile: Option<Profile>,
    blank_scope: Option<u64>,
    compression: FrameCompression,
    sink: W,
    labelled: CompactContent,
) -> Result<W, SegmentWriteError> {
    let dictionary =
        Dictionary::with_positions(rdf, references, labelled.positioned(), blank_scope)?;
    let counts = labelled.index_counts();
    let digest = labelled.content_digest;
    drop(labelled);
    let index = try_boxed(IndexObservations::default())?;
    let parity = try_boxed(Recorder::new_closing()?)?;
    let mut writer = SegmentWriter::open_with(
        sink,
        Some(parity),
        Some(index),
        SegmentDeclaration {
            profile,
            canonical: Some(CanonicalForm::V1),
            lineage: None,
        },
        Some(compression),
    )?;
    write_prefix(rdf, references, dictionary, blobs, &mut writer, |_, _| {})?;
    writer.finish_indexed(counts, digest.as_ref())
}

type BlobPlan<'a, 'file> = Vec<(&'a BlobEntry<'file>, Option<&'a [u8]>)>;

/// A complete typed conversion fold with distinct resolved reference entries
/// and present blob declarations in qualified-name order.
pub(crate) struct ConstructedCanonical<'a> {
    pub(crate) rdf: &'a RdfFold,
    pub(crate) references: &'a ReferenceFold,
    pub(crate) blobs: &'a [(&'a BlobEntry<'a>, Option<&'a [u8]>)],
}

impl ConstructedCanonical<'_> {
    pub(crate) fn size(&self) -> Result<u128, SegmentWriteError> {
        let terms = constructed_term_size(self.rdf, self.references)?;
        let rows = self.rdf.lines().count() as u128;
        let references =
            self.references.bindings.len() as u128 + self.references.suppressions.len() as u128;
        let blobs: u128 = self
            .blobs
            .iter()
            .map(|(blob, _)| blob.media_types.len().max(1) as u128)
            .sum();
        Ok(terms + rows + references + blobs)
    }

    pub(crate) fn label(
        &self,
        limit: Limit,
        capacity: &mut LabellingCapacity<'_>,
    ) -> Result<CompactContent, SegmentWriteError> {
        if self.rdf.has_held_rows() {
            return Err(SegmentWriteError::IncompleteFold);
        }
        digest_constructed_content(
            self.rdf,
            self.references,
            self.blobs.iter().map(|(entry, _)| *entry),
            self.size()?,
            limit,
            capacity,
        )
        .map_err(SegmentWriteError::Labelling)
    }

    pub(crate) fn write<W: Write>(
        &self,
        labelled: CompactContent,
        compression: FrameCompression,
        sink: W,
    ) -> Result<W, SegmentWriteError> {
        if self
            .blobs
            .iter()
            .any(|(entry, bytes)| !entry.present || bytes.is_none())
        {
            return Err(SegmentWriteError::IncompleteFold);
        }
        write_canonical_parts(
            self.rdf,
            self.references,
            self.blobs,
            None,
            None,
            compression,
            sink,
            labelled,
        )
    }
}

// Re-form only the ordinary frames, preserving the source blank labels
// and the actual opener as the wire anchor. The sink sees one flush per
// complete expected frame so it can compare the decoded content in place.
pub(in crate::v2) fn write_structure<W: Write>(
    graph: &RdfGraph<'_>,
    labelled: Option<&ContentLabelling>,
    opener: Digest,
    sink: W,
    region: impl Fn(&mut W, PackRegion),
) -> Result<W, SegmentWriteError> {
    let blobs = plan_blobs(graph)?.map_err(|_| SegmentWriteError::IncompleteFold)?;
    let dictionary = Dictionary::build(
        &graph.rdf,
        &graph.references,
        |_, label| Ok(BlankLabel::Stored(label)),
        false,
    )?;
    let index = try_boxed(IndexObservations::default())?;
    let mut writer = SegmentWriter::from_opener(sink, opener, index);
    write_prefix(
        &graph.rdf,
        &graph.references,
        dictionary,
        &blobs,
        &mut writer,
        region,
    )?;
    writer.append_index(
        labelled.map_or([0; 3], ContentLabelling::index_counts),
        labelled.and_then(|labels| labels.content_digest.as_ref()),
    )?;
    Ok(writer.into_inner())
}

fn write_prefix<W: Write>(
    rdf: &RdfFold,
    references: &ReferenceFold,
    mut dictionary: Dictionary<'_>,
    blobs: &[(&BlobEntry<'_>, Option<&[u8]>)],
    writer: &mut SegmentWriter<W>,
    region: impl Fn(&mut W, PackRegion),
) -> Result<(), SegmentWriteError> {
    let references = ReferenceRecords::new(references, |term| dictionary.id(term))?;
    region(&mut writer.sink, PackRegion::Value);
    write_values(writer, &mut dictionary.values)?;
    region(&mut writer.sink, PackRegion::Blob);
    write_blobs(writer, blobs)?;
    dictionary.write_rdf(rdf, writer)?;
    references.write(writer)?;
    writer.add_commit()?;
    Ok(())
}

fn plan_blobs<'a, 'file>(
    graph: &'a RdfGraph<'file>,
) -> io::Result<Result<BlobPlan<'a, 'file>, CompactionStop>> {
    let mut verified = FastMap::default();
    verified
        .try_reserve(graph.blobs.len())
        .map_err(io::Error::other)?;
    for blob in &graph.blobs {
        verified.insert(blob.name.digest, blob);
    }
    let mut plan = Vec::new();
    plan.try_reserve_exact(graph.blob_set.len())
        .map_err(io::Error::other)?;
    // The blob set is sorted by the BLAKE3 name, whose bytes come after the
    // same array, algorithm and byte-string heads for every blob.
    for entry in &graph.blob_set {
        let bytes = if entry.present {
            let blob = verified.get(&entry.name.digest);
            let Some(blob) = blob.filter(|blob| blob.name.length == entry.name.length) else {
                return Ok(Err(blob_stop(graph, entry, blob.is_some())));
            };
            Some(blob.bytes.as_ref())
        } else {
            None
        };
        plan.push((entry, bytes));
    }
    Ok(Ok(plan))
}

fn blob_stop(graph: &RdfGraph<'_>, entry: &BlobEntry<'_>, mut length: bool) -> CompactionStop {
    let mut missing = false;
    let mut digest = false;
    for recipe in graph
        .rebuilds
        .iter()
        .filter(|recipe| !recipe.is_value && recipe.name.digest == entry.name.digest)
    {
        match recipe.state {
            RebuildState::Refused { count } => {
                return CompactionStop::TotalRebuilt {
                    name: entry.name,
                    declaration: recipe.name,
                    count,
                };
            }
            RebuildState::MissingUnit => missing = true,
            RebuildState::BlobLength => {
                length |= recipe.has_all_units;
                missing |= !recipe.has_all_units;
            }
            RebuildState::BlobDigest => digest = true,
            RebuildState::Verified => {}
        }
    }
    if length {
        CompactionStop::BlobLength(entry.name)
    } else if missing && !digest {
        CompactionStop::MissingChunk(entry.name)
    } else {
        CompactionStop::BlobDigest(entry.name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v2::{
        Binding, Line, ReadCapacity, ReadGraph, Referent, ResolvedLeaf, Suppression,
        SuppressionClaim, Term, TypedValue, ValueName, read,
    };
    use purrdf_core::canonical_labelling::{LoweringRefusal, ViewError};

    #[test]
    fn constructed_canonical_size_matches_the_read_of_its_written_records() {
        let mut rdf = RdfFold::default();
        let subject = rdf
            .intern_term(Term::Blank {
                segment: 9,
                label: (&b"b"[..]).into(),
            })
            .unwrap();
        let predicate = rdf.intern_term(Term::Iri("urn:p".into())).unwrap();
        let literal = rdf.intern_literal_value(TypedValue::Boolean(true)).unwrap();
        let child = rdf
            .intern_term(Term::Triple([subject, predicate, literal]))
            .unwrap();
        let parent = rdf
            .intern_term(Term::Triple([subject, predicate, child]))
            .unwrap();
        let _unused = rdf
            .intern_term(Term::Triple([subject, predicate, parent]))
            .unwrap();
        rdf.add_line(Line::Quad([subject, predicate, parent], None))
            .unwrap();
        let bytes = b"held blob";
        let blob = BlobEntry {
            name: ValueName::of(bytes),
            present: true,
            media_types: vec!["text/plain".into()],
        };
        let mut references = ReferenceFold::default();
        references.bindings.push(Binding {
            term: ResolvedLeaf::Named(subject),
            referent: Referent::Blob(blob.name.digest),
        });
        references.suppressions.push(SuppressionClaim {
            offset: 0,
            entry: Suppression::Term(ResolvedLeaf::Named(parent)),
        });
        let constructed = ConstructedCanonical {
            rdf: &rdf,
            references: &references,
            blobs: &[(&blob, Some(bytes))],
        };
        let limit = Limit::new(u64::MAX);
        assert_eq!(constructed.size().unwrap(), 6);
        assert!(matches!(
            constructed.label(limit, &mut LabellingCapacity::new(5, u64::MAX)),
            Err(SegmentWriteError::Labelling(ViewError::Lowering(
                LoweringRefusal::Size { .. }
            )))
        ));
        let prepared = constructed
            .label(limit, &mut LabellingCapacity::new(6, u64::MAX))
            .unwrap();
        let digest = prepared.content_digest;
        let level = FrameCompression::level(CANONICAL_LEVEL).unwrap();
        let file = constructed.write(prepared, level, Vec::new()).unwrap();
        let ReadGraph::Second(graph) = read(&file, ReadCapacity::default()).unwrap() else {
            panic!("constructed canonical file is generation 2");
        };
        assert_eq!(graph.labelling_size(), Some(6));
        let reread = graph
            .label_read(limit, &mut LabellingCapacity::new(6, u64::MAX))
            .unwrap();
        assert_eq!(reread.file.unwrap().unwrap().content_digest, digest);
    }
}
