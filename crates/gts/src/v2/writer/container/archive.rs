// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! One-shot validation of the actual destination archive and its proposed suffix.

use std::{
    collections::TryReserveError,
    fmt,
    io::{self, Write},
};

use purrdf_hash::{error::ErrorValue, hex::Lower};

use crate::v2::{
    FileEnd, FoldError, Line, Profile, ProfileViolation, RdfFold, RdfGraph, ReadError, ReadGraph,
    ReadLimits, Referent, ResolvedLeaf, ResolvedReferent, Term, TermId,
    profile::container::{
        ArchiveTip, archive_tip,
        facts::{Facts, Property},
    },
    read_with_limits,
};

use super::{
    ContainerBlob, ContainerExportCommits, SegmentWriteError, SegmentWriter, prepare, write_export,
};
use crate::v2::writer::write_buffer;

/// An export could not be appended to the archive.
#[derive(Debug)]
#[non_exhaustive]
pub enum ContainerWriteError {
    /// A memory reservation failed.
    Allocation(TryReserveError),
    /// The core reader failed while checking the prefix or the candidate.
    Read(ReadError),
    /// The core writer failed while encoding the new segment.
    Write(SegmentWriteError),
    /// The derived previous-export statement could not be added to the fold.
    Fold(FoldError),
    /// A nonempty destination has generation 1 content.
    FirstGeneration,
    /// The existing or candidate archive lacks a complete readable history.
    History {
        /// How the read ended.
        end: FileEnd,
        /// Number of omitted content items and framing regions.
        left_out: u64,
        /// Number of segments whose openers prevented admission.
        skipped_segments: usize,
        /// Number of blob declarations with conflicting lengths.
        blob_length_conflicts: usize,
    },
    /// The visible history has no uniquely determined latest export.
    UndefinedTip,
    /// The archive contains a suppression frame.
    Suppression,
    /// The whole reader reported a container profile violation.
    Profile(ProfileViolation),
    /// An archive binding names an unavailable state or blob.
    Binding(Referent),
    /// The authored fold specifies `previousExport`, which the writer derives.
    AuthoredPredecessor,
    /// The requested term is not the sole authored export with an IRI name.
    Export(TermId),
    /// An observation has no unique resource IRI, export or optional graph.
    Observation(TermId),
    /// Two observations in the export name the same resource.
    DuplicateResource {
        /// One observation naming the repeated resource.
        first: TermId,
        /// The other observation naming the repeated resource.
        second: TermId,
    },
    /// More than one observation names the graph.
    SharedGraph(TermId),
    /// The named graph has neither content nor an explicit empty graph line.
    MissingGraph(TermId),
    /// A blob declaration names no observation of the export.
    UnknownBlobObservation(TermId),
    /// An observation received more than one blob declaration.
    DuplicateBlob(TermId),
    /// An authored line has no export or observation owner.
    Unowned(Line),
}

impl From<TryReserveError> for ContainerWriteError {
    fn from(cause: TryReserveError) -> Self {
        Self::Allocation(cause)
    }
}

impl fmt::Display for ContainerWriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Allocation(cause) => write!(f, "could not reserve archive storage ({cause})"),
            Self::Read(cause) => write!(f, "could not read the archive ({cause})"),
            Self::Write(cause) => write!(f, "could not write the export ({cause})"),
            Self::Fold(cause) => write!(f, "could not add the previous export ({cause})"),
            Self::FirstGeneration => f.write_str("cannot append a container export to a generation 1 file"),
            Self::History { end, left_out, skipped_segments, blob_length_conflicts } => write!(
                f,
                "expected a readable history ending at a commit (end {end:?}, {left_out} omissions, {skipped_segments} skipped segments, {blob_length_conflicts} blob length conflicts)"
            ),
            Self::UndefinedTip => f.write_str("the archive has no uniquely determined latest export"),
            Self::Suppression => f.write_str("a container archive cannot contain suppression frames"),
            Self::Profile(finding) => {
                write!(f, "container check {} failed in segment {}", finding.check.number(), finding.segment)?;
                if let Some(count) = finding.count {
                    write!(f, " ({count} affected items)")?;
                }
                Ok(())
            }
            Self::Binding(referent) => {
                let (kind, digest) = binding_parts(referent);
                write!(f, "no readable {kind} referent for archive binding {}", Lower(digest))
            }
            Self::AuthoredPredecessor => f.write_str("the previous export is derived from the destination; omit its statement from the authored fold"),
            Self::Export(id) => write!(f, "term {} must be the sole authored export and must be an IRI", id.index()),
            Self::Observation(id) => write!(f, "observation term {} must name one resource IRI, this export, and at most one graph", id.index()),
            Self::DuplicateResource { first, second } => write!(f, "observation terms {} and {} name the same resource", first.index(), second.index()),
            Self::SharedGraph(id) => write!(f, "graph term {} has more than one observation owner", id.index()),
            Self::MissingGraph(id) => write!(f, "graph term {} needs content or an explicit empty graph line", id.index()),
            Self::UnknownBlobObservation(id) => write!(f, "blob declaration names an unknown observation at term {}", id.index()),
            Self::DuplicateBlob(id) => write!(f, "observation term {} has more than one blob declaration", id.index()),
            Self::Unowned(line) => write!(f, "authored line has no export or observation owner ({line:?})"),
        }
    }
}

impl std::error::Error for ContainerWriteError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Allocation(cause) => Some(cause),
            Self::Read(cause) => Some(cause),
            Self::Write(cause) => Some(cause),
            Self::Fold(cause) => Some(cause),
            _ => None,
        }
    }
}

impl purrdf_hash::error::StructuredError for ContainerWriteError {
    purrdf_hash::error_visit! {
        Allocation(cause) => "gts-container-allocation" { "cause" => Cause(cause) },
        Read(cause) => "gts-container-read" { "cause" => Cause(cause) },
        Write(cause) => "gts-container-write" { "cause" => Cause(cause) },
        Fold(cause) => "gts-container-fold" { "cause" => Cause(cause) },
        FirstGeneration => "gts-container-first-generation" {},
        History { end, left_out, skipped_segments, blob_length_conflicts } => "gts-container-history" {
            "end" => Code(file_end_code(*end)),
            "left_out" => Unsigned(u128::from(*left_out)),
            "skipped_segments" => Unsigned(*skipped_segments as u128),
            "blob_length_conflicts" => Unsigned(*blob_length_conflicts as u128),
        },
        UndefinedTip => "gts-container-undefined-tip" {},
        Suppression => "gts-container-suppression" {},
        Profile(finding) => "gts-container-profile" {
            "profile" => Unsigned(u128::from(finding.check.profile() as u8)),
            "check" => Unsigned(u128::from(finding.check.number())),
            "segment" => Unsigned(u128::from(finding.segment)),
            "position" => Value(finding.position.map_or(ErrorValue::Absent, |value| ErrorValue::Unsigned(u128::from(value)))),
            "offset" => Value(finding.offset.map_or(ErrorValue::Absent, |value| ErrorValue::ByteCount(u128::from(value)))),
            "length" => Value(finding.length.map_or(ErrorValue::Absent, |value| ErrorValue::ByteCount(u128::from(value)))),
            "count" => Value(finding.count.map_or(ErrorValue::Absent, |value| ErrorValue::Unsigned(u128::from(value)))),
        },
        Binding(referent) => "gts-container-binding" {
            "kind" => Code(binding_parts(referent).0), "digest" => Bytes(binding_parts(referent).1),
        },
        AuthoredPredecessor => "gts-container-authored-predecessor" {},
        Export(term) => "gts-container-authored-export" { "term" => Unsigned(term.index() as u128) },
        Observation(term) => "gts-container-authored-observation" { "term" => Unsigned(term.index() as u128) },
        DuplicateResource { first, second } => "gts-container-duplicate-resource" {
            "first" => Unsigned(first.index() as u128), "second" => Unsigned(second.index() as u128),
        },
        SharedGraph(term) => "gts-container-shared-graph" { "term" => Unsigned(term.index() as u128) },
        MissingGraph(term) => "gts-container-missing-graph" { "term" => Unsigned(term.index() as u128) },
        UnknownBlobObservation(term) => "gts-container-unknown-blob-observation" { "term" => Unsigned(term.index() as u128) },
        DuplicateBlob(term) => "gts-container-duplicate-blob" { "term" => Unsigned(term.index() as u128) },
        Unowned(line) => "gts-container-unowned-line" { "line" => List(line_parts(line)) },
    }
}

const fn file_end_code(end: FileEnd) -> &'static str {
    match end {
        FileEnd::NotRead => "not-read",
        FileEnd::Undelimitable => "undelimitable",
        FileEnd::Torn => "torn",
        FileEnd::NoCommit => "no-commit",
        FileEnd::AfterCommit => "after-commit",
        FileEnd::AtAuthenticatedCommit => "at-authenticated-commit",
        FileEnd::AtValidCommit => "at-valid-commit",
    }
}

fn binding_parts(referent: &Referent) -> (&'static str, &[u8; crate::v2::DIGEST_LENGTH]) {
    match referent {
        Referent::Blob(digest) => ("blob", digest),
        Referent::Frame(digest) => ("frame", digest),
        Referent::State(digest) => ("state", digest),
    }
}

fn line_parts(line: &Line) -> impl ExactSizeIterator<Item = ErrorValue<'_>> {
    // Record the row family, its three term slots, the graph and multiplicity.
    let (kind, terms, graph, count) = match *line {
        Line::Quad(terms, graph) => ("quad", terms.map(Some), graph, None),
        Line::ReifierBinding([reifier, triple], graph) => (
            "reifier-binding",
            [Some(reifier), Some(triple), None],
            graph,
            None,
        ),
        Line::Annotation(terms, count, graph) => {
            ("annotation", terms.map(Some), graph, Some(count.get()))
        }
        Line::EmptyGraph(graph) => ("empty-graph", [None; 3], Some(graph), None),
    };
    let handle = |term: Option<TermId>| {
        term.map_or(ErrorValue::Absent, |id| {
            ErrorValue::Unsigned(id.index() as u128)
        })
    };
    [
        ErrorValue::Code(kind),
        handle(terms[0]),
        handle(terms[1]),
        handle(terms[2]),
        handle(graph),
        count.map_or(ErrorValue::Absent, |value| {
            ErrorValue::Unsigned(u128::from(value))
        }),
    ]
    .into_iter()
}

/// Append one export to empty bytes or to a readable generation 2 history.
///
/// The fold supplies the export metadata and the observations and graphs of
/// that export. `export` is a term handle from that fold. Supply blob
/// declarations separately. The writer derives the previous export and writes
/// the blob and state bindings. Neither the typed RDF media values nor the
/// destination prefix is rewritten.
///
/// The native whole reader checks the existing bytes and the candidate with
/// `limits`. These are read limits, not an allocation budget for the writer.
/// The writer appends directly to the destination without staging another
/// encoded suffix. A failed append leaves the contents of `archive` unchanged.
/// # Errors
/// Returns a native read, write, fold or storage failure, an invalid authored
/// export, or incompatible archive history.
#[expect(
    clippy::result_large_err,
    reason = "preserve native read failures without allocating on refusal"
)]
pub fn append_container_export(
    archive: &mut Vec<u8>,
    mut fold: RdfFold,
    export: TermId,
    blobs: &[ContainerBlob<'_>],
    limits: ReadLimits,
) -> Result<ContainerExportCommits, ContainerWriteError> {
    let previous = previous_export(archive, limits)?;
    let previous_property = Property::PreviousExport.iri();
    if let Some(predicate) = fold.find_term(&Term::Iri(previous_property.into()))
        && fold
            .lines()
            .any(|line| matches!(line, Line::Quad([_, p, _], None) if p == predicate))
    {
        return Err(ContainerWriteError::AuthoredPredecessor);
    }
    if let Some(previous) = previous {
        let previous = fold
            .intern_term(Term::Iri(previous.into()))
            .map_err(ContainerWriteError::Fold)?;
        let predicate = fold
            .intern_term(Term::Iri(previous_property.into()))
            .map_err(ContainerWriteError::Fold)?;
        fold.add_line(Line::Quad([export, predicate, previous], None))
            .map_err(ContainerWriteError::Fold)?;
    }

    let plan = prepare(fold, export, blobs)?;
    let mut append = UncommittedAppend::new(archive);
    let writer = SegmentWriter::open(&mut append, None, None, Some(Profile::Container), None)
        .map_err(SegmentWriteError::from)
        .map_err(ContainerWriteError::Write)?;
    let commits = write_export(&plan, writer).map_err(ContainerWriteError::Write)?;
    let state = Referent::State(commits.state);
    let graph = read_archive(append.archive, limits)?;
    if !matches!(
        graph.references.referents.get(&state),
        Some(ResolvedReferent::State(_))
    ) {
        return Err(ContainerWriteError::Binding(state));
    }
    append.committed = true;
    Ok(commits)
}

struct UncommittedAppend<'a> {
    archive: &'a mut Vec<u8>,
    prefix_length: usize,
    committed: bool,
}

impl<'a> UncommittedAppend<'a> {
    fn new(archive: &'a mut Vec<u8>) -> Self {
        Self {
            prefix_length: archive.len(),
            archive,
            committed: false,
        }
    }
}

impl Write for UncommittedAppend<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        write_buffer(self.archive, bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for UncommittedAppend<'_> {
    fn drop(&mut self) {
        if !self.committed {
            self.archive.truncate(self.prefix_length);
        }
    }
}

#[expect(
    clippy::result_large_err,
    reason = "preserve native read failures without allocating on refusal"
)]
fn previous_export(
    archive: &[u8],
    limits: ReadLimits,
) -> Result<Option<String>, ContainerWriteError> {
    if archive.is_empty() {
        return Ok(None);
    }
    let graph = read_archive(archive, limits)?;
    match archive_tip(&graph)? {
        ArchiveTip::Latest(term) => {
            let Some(Term::Iri(iri)) = graph.rdf.term(term) else {
                return Err(ContainerWriteError::UndefinedTip);
            };
            let mut copy = String::new();
            copy.try_reserve_exact(iri.len())?;
            copy.push_str(iri);
            Ok(Some(copy))
        }
        ArchiveTip::Empty => Ok(None),
        ArchiveTip::Undefined => Err(ContainerWriteError::UndefinedTip),
    }
}

#[expect(
    clippy::result_large_err,
    reason = "preserve native read failures without allocating on refusal"
)]
fn read_archive(archive: &[u8], limits: ReadLimits) -> Result<RdfGraph<'_>, ContainerWriteError> {
    let ReadGraph::Second(graph) =
        read_with_limits(archive, limits).map_err(ContainerWriteError::Read)?
    else {
        return Err(ContainerWriteError::FirstGeneration);
    };
    if graph.profile_suppressions != 0 {
        return Err(ContainerWriteError::Suppression);
    }
    if let Some(finding) = graph
        .profile_violations
        .iter()
        .find(|finding| finding.check.profile() == Profile::Container)
    {
        return Err(ContainerWriteError::Profile(*finding));
    }
    if !matches!(
        graph.end,
        FileEnd::AtValidCommit | FileEnd::AtAuthenticatedCommit
    ) || graph.left_out != 0
        || !graph.skipped_segments.is_empty()
        || !graph.blob_length_conflicts.is_empty()
    {
        return Err(ContainerWriteError::History {
            end: graph.end,
            left_out: graph.left_out,
            skipped_segments: graph.skipped_segments.len(),
            blob_length_conflicts: graph.blob_length_conflicts.len(),
        });
    }
    let facts = Facts::authoring(&graph.rdf)?;
    for binding in &graph.references.bindings {
        if let ResolvedLeaf::Named(id) = binding.term
            && let Some(subject) = facts.subjects.get(&id)
            && match binding.referent {
                Referent::Blob(_) => subject.observation,
                Referent::State(_) => subject.export,
                Referent::Frame(_) => false,
            }
            && !matches!(
                graph.references.referents.get(&binding.referent),
                Some(ResolvedReferent::State(_) | ResolvedReferent::Blob(_))
            )
        {
            return Err(ContainerWriteError::Binding(binding.referent));
        }
    }
    Ok(graph)
}
