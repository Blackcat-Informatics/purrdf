// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! File-tree authoring over the ordinary RDF, reference and blob writer.

use std::{borrow::Cow, fmt};

use crate::v2::{
    FileEnd, Profile, RdfFold, RdfGraph, ReadError, ReadGraph, ReadLimits, ReferenceFold, Term,
    profile::files::authoring::validate_append, read_with_limits,
};

use super::{Digest, SegmentWriteError, SegmentWriter, UncommittedAppend, rdf::BlankLabel};

pub use crate::v2::profile::files::authoring::FilesWriteProblem;

/// Inline bytes to declare alongside a file-tree segment.
#[derive(Clone, Copy, Debug)]
pub struct FilesBlob<'a> {
    /// Exact blob bytes.
    pub bytes: &'a [u8],
    /// Media type to attach to this declaration, if supplied.
    pub media_type: Option<&'a str>,
}

/// Failure to author a file-tree segment.
#[derive(Debug)]
#[non_exhaustive]
pub enum FilesAppendError {
    /// The writer could not emit or validate the candidate.
    Write(SegmentWriteError),
    /// The native reader failed while checking the prior or candidate archive.
    Read(ReadError),
    /// A nonempty destination uses generation 1.
    FirstGeneration,
    /// The archive does not provide a complete history ending at a commit.
    History {
        /// How the whole read ended.
        end: FileEnd,
        /// Number of omitted items and framing regions.
        left_out: u64,
        /// Number of unreadable segments.
        skipped_segments: usize,
        /// Number of conflicting blob length declarations.
        blob_length_conflicts: usize,
    },
    /// The appended bytes did not become a distinct readable Files segment.
    CandidateSegment,
}

impl From<SegmentWriteError> for FilesAppendError {
    fn from(error: SegmentWriteError) -> Self {
        Self::Write(error)
    }
}

impl fmt::Display for FilesAppendError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Write(error) => error.fmt(formatter),
            Self::Read(error) => error.fmt(formatter),
            Self::FirstGeneration => {
                formatter.write_str("cannot append a Files segment to generation 1")
            }
            Self::History {
                end,
                left_out,
                skipped_segments,
                blob_length_conflicts,
            } => write!(
                formatter,
                "expected complete Files history at a commit (end {end:?}, {left_out} omissions, {skipped_segments} skipped segments, {blob_length_conflicts} blob length conflicts)"
            ),
            Self::CandidateSegment => {
                formatter.write_str("append did not produce a distinct readable Files segment")
            }
        }
    }
}

impl std::error::Error for FilesAppendError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Write(error) => Some(error),
            Self::Read(error) => Some(error),
            Self::FirstGeneration | Self::History { .. } | Self::CandidateSegment => None,
        }
    }
}

impl thin_rust_error::StructuredError for FilesAppendError {
    thin_rust_error::error_visit! {
        Write(error) => "gts-files-append-write" { "cause" => Cause(error) },
        Read(error) => "gts-files-append-read" { "cause" => Cause(error) },
        FirstGeneration => "gts-files-append-generation" {},
        History { end, left_out, skipped_segments, blob_length_conflicts } => "gts-files-append-history" {
            "end" => Code(end.error_code()),
            "left_out" => Unsigned(u128::from(*left_out)),
            "skipped_segments" => Unsigned(*skipped_segments as u128),
            "blob_length_conflicts" => Unsigned(*blob_length_conflicts as u128),
        },
        CandidateSegment => "gts-files-append-segment" {},
    }
}

/// Append a committed Files segment to an empty destination or a valid file tree.
///
/// Use term handles from `fold` for named reference leaves and typed P3 blank
/// pairs for nodes in earlier segments. Supply declarations for new blob bytes
/// or bind entries to visible declarations already present in the archive.
/// A removal requires term suppressions for the old entry and its record nodes.
/// Hide or rewrite hard links to removed entries and use a fresh term for each
/// replacement. The native whole reader judges both the prior archive and the
/// actual candidate using `limits`. Rejection leaves the destination unchanged.
///
/// The return value is the identifier of the new commit frame.
///
/// # Errors
/// Returns a write or read failure, incomplete history, or a Files authoring
/// violation.
#[expect(
    clippy::result_large_err,
    reason = "preserve native read errors without allocating during refusal"
)]
pub fn append_files_segment(
    archive: &mut Vec<u8>,
    fold: &RdfFold,
    references: &ReferenceFold,
    blobs: &[FilesBlob<'_>],
    limits: ReadLimits,
) -> Result<Digest, FilesAppendError> {
    let mut append = UncommittedAppend::new(archive);
    let commit = write_segment(&mut append, fold, references, blobs)?;
    let prefix_length = append.prefix_length;
    let previous = (prefix_length != 0)
        .then(|| read_archive(&append.archive[..prefix_length], limits))
        .transpose()?;
    let candidate = read_archive(append.archive, limits)?;
    let segment = candidate
        .profile_declarations
        .last()
        .filter(|declaration| declaration.profile == Profile::Files)
        .map(|declaration| declaration.segment)
        .filter(|&ordinal| {
            candidate
                .segment_extents()
                .last()
                .is_some_and(|(last, bytes)| last == ordinal && bytes.start == prefix_length)
        })
        .ok_or(FilesAppendError::CandidateSegment)?;
    validate_append(previous.as_ref(), &candidate, fold, |id, term| {
        if matches!(term, Term::Blank { .. }) {
            // This is the first RDF batch in the segment and starts at ID zero.
            // The native writer defines this term with its arrival label.
            let label = BlankLabel::arrival(u64::try_from(id.index()).ok()?);
            candidate.rdf.find_term(&Term::Blank {
                segment,
                label: Cow::Borrowed(label.bytes()),
            })
        } else {
            candidate.rdf.find_term(term)
        }
    })?;
    append.committed = true;
    Ok(commit)
}

fn write_segment(
    sink: &mut UncommittedAppend<'_>,
    fold: &RdfFold,
    references: &ReferenceFold,
    blobs: &[FilesBlob<'_>],
) -> Result<Digest, SegmentWriteError> {
    let mut writer = SegmentWriter::open(sink, None, None, Some(Profile::Files), None)?;
    for blob in blobs {
        writer.add_chunked_blob(blob.bytes, blob.media_type)?;
    }
    writer.add_rdf_with_references(fold, references)?;
    writer.add_commit()
}

#[expect(
    clippy::result_large_err,
    reason = "preserve native read errors without allocating during refusal"
)]
fn read_archive(archive: &[u8], limits: ReadLimits) -> Result<RdfGraph<'_>, FilesAppendError> {
    let ReadGraph::Second(graph) =
        read_with_limits(archive, limits).map_err(FilesAppendError::Read)?
    else {
        return Err(FilesAppendError::FirstGeneration);
    };
    let graph = graph
        .require_complete_content()
        .map_err(FilesAppendError::Read)?;
    if !matches!(
        graph.end,
        FileEnd::AtValidCommit | FileEnd::AtAuthenticatedCommit
    ) || graph.left_out != 0
        || !graph.skipped_segments.is_empty()
        || !graph.blob_length_conflicts.is_empty()
    {
        return Err(FilesAppendError::History {
            end: graph.end,
            left_out: graph.left_out,
            skipped_segments: graph.skipped_segments.len(),
            blob_length_conflicts: graph.blob_length_conflicts.len(),
        });
    }
    Ok(graph)
}
