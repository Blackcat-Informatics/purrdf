// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::{fmt, io};

use purrdf_lex::allocation::try_boxed;

use crate::v2::read::read_for_orphan_close;
use crate::v2::sealing::SealingInputs;
use crate::v2::{ReadError, ReadLimits, SignatureInputs};

use super::{Buffer, SegmentWriteError, SegmentWriter, index::IndexObservations};

/// Result of attempting to close the final segment of an observed file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum OrphanClose {
    /// The closing index, offsets and locator were appended together.
    Closed,
    /// The read did not establish an eligible segment and its closing claims.
    NotEligible,
    /// The destination length changed before the conditional append.
    LengthChanged,
}

/// A native read, staging or publication failure during orphan closure.
#[derive(Debug)]
#[non_exhaustive]
pub enum OrphanCloseError {
    /// The whole read or its fold labelling failed.
    Read(Box<ReadError>),
    /// The index, offsets or locator could not be staged.
    Stage(SegmentWriteError),
    /// The destination could not perform the conditional append.
    Publish(io::Error),
}

impl fmt::Display for OrphanCloseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(error) => error.fmt(f),
            Self::Stage(error) => error.fmt(f),
            Self::Publish(error) => error.fmt(f),
        }
    }
}

purrdf_lex::error_source!(OrphanCloseError {
    Read,
    Stage,
    Publish
});

impl thin_rust_error::StructuredError for OrphanCloseError {
    thin_rust_error::error_visit! {
        Read(error) => "gts-v2-orphan-close-read" { "cause" => Cause(error.as_ref()) },
        Stage(error) => "gts-v2-orphan-close-stage" { "cause" => Cause(error) },
        Publish(error) => "gts-v2-orphan-close-publish" { "cause" => Cause(error) },
    }
}

/// Close an orphaned final segment after verifying its claims in a whole read.
///
/// `observed` is a complete observation of the same append-only file passed
/// to the callback, with no failed source reads. The callback compares the
/// current length to the supplied offset and appends the entire suffix at
/// that offset as one operation. The length check and append must be
/// serialized against all other writers. It returns `Ok(false)` without
/// writing anything on a length mismatch. The callback is not invoked when
/// a segment or Bundle member does not establish registry 3, the read cannot verify
/// the claims, the segment already has closing items,
/// or the file ends in an incomplete item.
///
/// Closure adds no ordinary content or commit and returns no open writer.
/// The final parity span would include the new index and was not complete in
/// the read, so no parity is appended. To recover a torn item before writing
/// a new segment, use [`super::append_checked`] instead.
///
/// # Errors
/// A native read or staging failure makes no append attempt. A publication
/// error is the callback's error and may leave the outcome unknown. The
/// callback must never publish a partial suffix, including on error.
pub fn close_orphan<W>(
    sink: &mut W,
    observed: &[u8],
    limits: ReadLimits,
    signatures: &SignatureInputs<'_>,
    sealing: Option<&SealingInputs>,
    append_if_length: impl FnOnce(&mut W, u64, &[u8]) -> io::Result<bool>,
) -> Result<OrphanClose, OrphanCloseError> {
    let closing =
        read_for_orphan_close(observed, limits, signatures, sealing).map_err(|error| {
            try_boxed(error).map_or_else(
                |cause| OrphanCloseError::Stage(io::Error::other(cause).into()),
                OrphanCloseError::Read,
            )
        })?;
    let Some((prefix, labelled)) = closing else {
        return Ok(OrphanClose::NotEligible);
    };
    let end = observed.len() as u64;
    let mut writer = SegmentWriter::after_opener(Buffer::default(), prefix.opener, end);
    writer.head = Some(prefix.head);
    writer.range = prefix.range;
    writer.distribution = prefix.distribution;
    let index =
        IndexObservations::observed(prefix.runs, prefix.index, prefix.lengths, prefix.length);
    writer.index = Some(
        try_boxed(index)
            .map_err(|cause| OrphanCloseError::Stage(io::Error::other(cause).into()))?,
    );
    let suffix = writer
        .finish_indexed(labelled.index_counts(), labelled.content_digest.as_ref())
        .map_err(OrphanCloseError::Stage)?;
    append_if_length(sink, end, &suffix.0)
        .map(|written| {
            if written {
                OrphanClose::Closed
            } else {
                OrphanClose::LengthChanged
            }
        })
        .map_err(OrphanCloseError::Publish)
}
