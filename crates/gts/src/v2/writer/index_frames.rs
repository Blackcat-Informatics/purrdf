// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The writers of a `string_index` (P5-23d) and a `source_index` (P5-23g).
//!
//! Both frames are stored plainly, so neither is compressed or referenced.

use std::io::{self, Write};

use purrdf_lex::cbor::head;

use super::summary::SummaryLaw;
use super::{Digest, FrameType, SegmentWriteError, SegmentWriter, StoredForm, payload_digest};
use crate::v2::fields::{Fields, write_option, write_uint};
use crate::v2::snapshot::transport::REGISTRY;
use crate::v2::summary::{self, UnitFilter};
use crate::v2::working::Working;
use crate::v2::{BLAKE3_256, MalformedReason, WireError};

fn refused(reason: MalformedReason) -> SegmentWriteError {
    SegmentWriteError::Summary(WireError::new(reason, 0))
}

/// A filter over the keys of one unit occurrence (P5-23d).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StringIndex {
    /// The ordinary position of the blob, chunk or pack the occurrence is in.
    pub target_position: u64,
    /// The pack member, absent for a blob or a chunk.
    pub member: Option<u64>,
    /// The name of the occurrence: its `H_ctx(unit, bytes)` digest.
    pub target_name: Digest,
    /// The length of the occurrence in bytes.
    pub target_length: u64,
    /// The law of the index.
    pub law: SummaryLaw,
    /// The filter of the occurrence's keys.
    pub filter: UnitFilter,
}

/// The `source_index_family` of a posting group (P2 §9b).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceIndexFamily {
    /// Terms, referents and declarations.
    Binding = 1,
    /// Reifier targets and annotations.
    Statement = 2,
    /// Hiding selectors.
    Suppression = 3,
    /// Graph-scoped edges and empty graphs.
    Adjacency = 4,
    /// Definitions and triple components.
    Dictionary = 5,
    /// Ordered typed definitions and residuals.
    TypedValue = 6,
}

/// The ordinals of one key at one ordinary position.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PostingGroup {
    /// The posting key: 32 bytes, or 17 in the typed value family.
    pub key: Vec<u8>,
    /// The ordinary position of the source frame.
    pub position: u64,
    /// The zero-based ordinals within the frame, strictly increasing.
    pub ordinals: Vec<u64>,
}

/// Posting groups over an interval of the ordinary frames of a segment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceIndex {
    /// The family of the groups.
    pub family: SourceIndexFamily,
    /// The law of the index.
    pub law: SummaryLaw,
    /// The ordinary position of the first covered frame.
    pub first_frame: u64,
    /// The number of covered frames.
    pub frame_count: u64,
    /// The groups, ascending by key then position.
    pub groups: Vec<PostingGroup>,
}

fn string_index_payload(filter: &UnitFilter) -> Result<Vec<u8>, SegmentWriteError> {
    let mut out = Vec::new();
    out.try_reserve_exact(filter.fingerprints().len() + 32)
        .map_err(io::Error::other)?;
    head::push_head(&mut out, head::ARRAY, 4);
    head::push_head(&mut out, head::UNSIGNED, filter.seed());
    head::push_head(&mut out, head::UNSIGNED, filter.segment_length());
    head::push_head(&mut out, head::UNSIGNED, filter.segment_count());
    head::write_bytes(&mut out, filter.fingerprints())?;
    Ok(out)
}

fn string_index_content(index: &StringIndex) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    out.try_reserve_exact(64).map_err(io::Error::other)?;
    out.push(0x86);
    write_uint(&mut out, index.target_position)?;
    write_option(&mut out, index.member, |out, member| {
        write_uint(out, member)
    })?;
    out.push(0x82);
    write_uint(&mut out, BLAKE3_256)?;
    head::write_bytes(&mut out, &index.target_name)?;
    write_uint(&mut out, index.target_length)?;
    write_uint(&mut out, 1)?;
    write_uint(&mut out, index.law as u64)?;
    Ok(out)
}

/// The encoded length of the head of `value`.
fn head_length(value: u64) -> u128 {
    head::head_len(value) as u128
}

/// Encode one group deterministically: a list of differences unless a bitmap
/// is strictly shorter.
fn group(out: &mut Vec<u8>, group: &PostingGroup) -> Result<(), SegmentWriteError> {
    let ([base, .., last] | [base @ last]) = group.ordinals.as_slice() else {
        return Err(refused(MalformedReason::WrongLength));
    };
    let mut list = head_length(group.ordinals.len() as u64 - 1);
    for pair in group.ordinals.windows(2) {
        let [before, after] = pair else {
            continue;
        };
        if after <= before {
            return Err(refused(MalformedReason::UnorderedOrRepeated));
        }
        list += head_length(after - before);
    }
    let bytes = u128::from(last - base) / 8 + 1;
    let bitmap = u64::try_from(bytes).map_or(9, head_length) + bytes;
    head::push_head(out, head::ARRAY, 5);
    head::write_bytes(out, &group.key)?;
    head::push_head(out, head::UNSIGNED, group.position);
    head::push_head(out, head::UNSIGNED, *base);
    if bitmap < list {
        out.push(0xf5);
        let mut bits = Vec::new();
        bits.try_reserve_exact(bytes as usize)
            .map_err(io::Error::other)?;
        bits.resize(bytes as usize, 0_u8);
        for ordinal in &group.ordinals {
            let offset = ordinal - base;
            bits[(offset / 8) as usize] |= 1 << (offset % 8);
        }
        head::write_bytes(out, &bits)?;
    } else {
        out.push(0xf4);
        head::push_head(out, head::ARRAY, group.ordinals.len() as u64 - 1);
        for pair in group.ordinals.windows(2) {
            if let [before, after] = pair {
                head::push_head(out, head::UNSIGNED, after - before);
            }
        }
    }
    Ok(())
}

fn source_index_payload(index: &SourceIndex) -> Result<Vec<u8>, SegmentWriteError> {
    let mut out = Vec::new();
    out.try_reserve_exact(64).map_err(io::Error::other)?;
    head::push_head(&mut out, head::ARRAY, index.groups.len() as u64);
    for entry in &index.groups {
        group(&mut out, entry)?;
    }
    Ok(out)
}

fn failure(failure: &Working) -> SegmentWriteError {
    match *failure {
        Working::Malformed(error) => SegmentWriteError::Summary(error),
        // A registry three frame has no code a later registry holds.
        Working::Later(offset) => {
            SegmentWriteError::Summary(WireError::new(MalformedReason::UnregisteredValue, offset))
        }
    }
}

impl<W: Write> SegmentWriter<W> {
    /// Append a `string_index` frame (P5-23d).
    ///
    /// The frame is ordinary, noncritical and non-transparent, stored plainly
    /// and contributes nothing to the fold. Indexes of one segment are in
    /// strictly increasing order of target position, then member. The writer
    /// judges the frame with the admission a reader applies to the same bytes.
    /// The caller names the occurrence and builds the filter from its bytes;
    /// the writer does not read the target. An index discloses the keys of
    /// its unit and permits tests of guessed bytes.
    ///
    /// # Errors
    /// Returns [`SegmentWriteError::SummaryRegistry`] for a segment below
    /// registry version three, [`SegmentWriteError::Summary`] for a frame a
    /// reader refuses at admission and a sink or allocation error otherwise.
    /// A refused frame writes nothing and leaves the writer usable.
    pub fn add_string_index(&mut self, index: &StringIndex) -> Result<Digest, SegmentWriteError> {
        if !self.references {
            return Err(SegmentWriteError::SummaryRegistry);
        }
        self.ensure_open()?;
        self.flush_pending_terms()?;
        let payload = string_index_payload(&index.filter)?;
        let content = string_index_content(index)?;
        let mut state = self.summaries;
        summary::check_string_index(Fields::new(&content), &payload, REGISTRY, &mut state)
            .map_err(|error| failure(&error))?;
        let identifier = self.append_plain(FrameType::StringIndex, &payload, &content)?;
        self.summaries = state;
        Ok(identifier)
    }

    /// Append a `source_index` frame (P5-23g).
    ///
    /// The frame is ordinary, noncritical and non-transparent, stored plainly
    /// and contributes nothing to the fold. Intervals of one family are
    /// disjoint and increasing and cover only frames before the index. Each
    /// group is written as a difference list unless a bitmap is strictly
    /// shorter. The writer judges the frame with the admission a reader
    /// applies to the same bytes and does not derive the groups from the
    /// records they cover.
    ///
    /// # Errors
    /// As [`Self::add_string_index`].
    pub fn add_source_index(&mut self, index: &SourceIndex) -> Result<Digest, SegmentWriteError> {
        if !self.references {
            return Err(SegmentWriteError::SummaryRegistry);
        }
        self.ensure_open()?;
        self.flush_pending_terms()?;
        let payload = source_index_payload(index)?;
        let mut content = Vec::new();
        content.try_reserve_exact(40).map_err(io::Error::other)?;
        content.push(0x85);
        write_uint(&mut content, index.family as u64)?;
        write_uint(&mut content, 1)?;
        write_uint(&mut content, index.law as u64)?;
        write_uint(&mut content, index.first_frame)?;
        write_uint(&mut content, index.frame_count)?;
        let position = self.range.count().get() - 1;
        let mut state = self.summaries;
        summary::check_source_index(
            Fields::new(&content),
            &payload,
            position,
            REGISTRY,
            &mut state,
        )
        .map_err(|error| failure(&error))?;
        let identifier = self.append_plain(FrameType::SourceIndex, &payload, &content)?;
        self.summaries = state;
        Ok(identifier)
    }

    fn append_plain(
        &mut self,
        frame_type: FrameType,
        payload: &[u8],
        content: &[u8],
    ) -> Result<Digest, SegmentWriteError> {
        self.check_distribution_size(
            frame_type,
            crate::v2::FrameField::DecodedLength,
            payload.len() as u64,
        )?;
        self.append_stored(
            frame_type,
            core::iter::once(payload),
            payload.len() as u64,
            &payload_digest(payload),
            StoredForm::Plain,
            |output| output.write_all(content),
        )
    }
}
