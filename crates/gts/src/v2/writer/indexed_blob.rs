// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::io::{self, Write};

use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};

use super::{
    CompositeSigning, Digest, FrameCompression, PostingGroup, SegmentWriteError, SegmentWriter,
    SourceIndex, SourceIndexFamily, StringIndex, SummaryLaw,
};
use crate::cose::SigningKeyRef;
use crate::v2::summary::{UnitFilter, blob_declaration_key};

/// An index that can describe a direct blob occurrence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlobIndex {
    /// A type 25 filter of the exact blob bytes.
    Substring,
    /// A type 26 family 1 posting for the qualified blob name.
    Declaration,
}

impl BlobIndex {
    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::Substring => "substring",
            Self::Declaration => "declaration",
        }
    }
}

/// Which content indexes to emit in a structurally indexed blob segment.
#[derive(Clone, Copy, Debug)]
pub enum BlobIndexes<'a> {
    /// Emit only the selected kinds. An empty slice emits only the closing index.
    Explicit(&'a [BlobIndex]),
    /// Emit both indexes applicable to a direct blob.
    AllApplicable,
}

/// Authoring choices for a structurally indexed segment containing one clear blob.
#[derive(Debug)]
pub struct BlobSegmentOptions<'a> {
    /// Opaque media type label for the blob.
    pub media_type: Option<&'a str>,
    /// Elect frame compression. A blob is stored plainly if compression cannot save bytes.
    pub compression: Option<FrameCompression>,
    /// Content indexes to derive from the blob.
    pub indexes: BlobIndexes<'a>,
    /// The law written into the selected content indexes.
    pub law: SummaryLaw,
    /// Commit signing keys. An empty list explicitly elects an unsigned commit.
    pub signers: &'a [SigningKeyRef<'a>],
    /// Randomness policy for the supplied signers.
    pub signing: CompositeSigning<'a>,
    /// Write erasure recovery parity for the segment.
    pub parity: bool,
}

/// Write and flush a closed registry 3 segment containing one clear blob.
///
/// The requested content indexes are written plainly in a fixed order and
/// covered by the commit. The final structural index describes the covered
/// frame range and carries no RDF fold claims. A substring index discloses
/// information about the blob's bytes and permits tests of guesses.
///
/// # Errors
/// A repeated index kind returns [`SegmentWriteError::DuplicateBlobIndex`].
/// Failure to construct the substring filter returns
/// [`SegmentWriteError::UnitFilter`]. Both failures leave the sink untouched.
/// Propagates admission, signing, allocation and sink failures from segment
/// authoring. Once output starts, a failure can leave a partially written
/// segment in the sink, including when a sink write or flush reports an error.
pub fn write_indexed_blob_segment<W: Write>(
    bytes: &[u8],
    sink: W,
    options: BlobSegmentOptions<'_>,
) -> Result<W, SegmentWriteError> {
    let mut substring = false;
    let mut declaration = false;
    match options.indexes {
        BlobIndexes::Explicit(indexes) => {
            for &index in indexes {
                let selected = match index {
                    BlobIndex::Substring => &mut substring,
                    BlobIndex::Declaration => &mut declaration,
                };
                if core::mem::replace(selected, true) {
                    return Err(SegmentWriteError::DuplicateBlobIndex(index));
                }
            }
        }
        BlobIndexes::AllApplicable => {
            substring = true;
            declaration = true;
        }
    }
    let filter = substring
        .then(|| UnitFilter::for_unit(bytes, 0))
        .transpose()
        .map_err(SegmentWriteError::UnitFilter)?;
    let mut writer = if options.parity {
        SegmentWriter::new_structural_indexed_with_parity(sink)?
    } else {
        SegmentWriter::new_structural_indexed(sink)?
    };
    if let Some(compression) = options.compression {
        writer = writer.compressed(compression);
    }
    let position = writer.range.count().get() - 1;
    let digest = writer.add_blob(bytes, options.media_type)?;
    if let Some(filter) = filter {
        writer.add_string_index(&StringIndex {
            target_position: position,
            member: None,
            target_name: digest,
            target_length: bytes.len() as u64,
            law: options.law,
            filter,
        })?;
    }
    if declaration {
        let index = declaration_index(&digest, position, options.law)?;
        writer.add_source_index(&index)?;
    }
    writer.add_signed_commit_with_mode(options.signers, options.signing)?;
    writer.close_indexed(Limit::new(0), &mut LabellingCapacity::new(0, 0))?;
    Ok(writer.into_inner())
}

fn declaration_index(digest: &Digest, position: u64, law: SummaryLaw) -> io::Result<SourceIndex> {
    let key = blob_declaration_key(digest);
    let mut group_key = Vec::new();
    group_key
        .try_reserve_exact(key.len())
        .map_err(io::Error::other)?;
    group_key.extend_from_slice(&key);
    let mut ordinals = Vec::new();
    ordinals.try_reserve_exact(1).map_err(io::Error::other)?;
    ordinals.push(0);
    let mut groups = Vec::new();
    groups.try_reserve_exact(1).map_err(io::Error::other)?;
    groups.push(PostingGroup {
        key: group_key,
        position,
        ordinals,
    });
    Ok(SourceIndex {
        family: SourceIndexFamily::Binding,
        law,
        first_frame: position,
        frame_count: 1,
        groups,
    })
}
