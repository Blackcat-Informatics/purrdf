// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use core::num::NonZeroU64;
use std::collections::TryReserveError;
use std::io::{self, Write};

use purrdf_lex::cbor::head;

use super::fields::{Fields, OptionShape, push};
use super::{
    ContentError, DIGEST_LENGTH, FrameCheck, FrameEnvelope, FrameField, FrameType, LinkState,
    MalformedReason, PayloadState, REGISTRY_VERSION, Range, WireError,
};

type Digest = [u8; DIGEST_LENGTH];

mod content;

pub(super) use content::{DirectoryRange, read_graph_entry, read_pack_member};
pub(super) use content::{IndexContent, PredicateCounts, write_member_table};
use content::{check_graph_directory, check_pack_members};

/// Comparisons of an index's claims with the observed ordinary prefix.
///
/// Each result is independent. Statistics and the content digest require
/// labelling the segment's fold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct IndexPrefixCheck {
    /// The frame count and head agree with the observed prefix.
    pub head_matches: bool,
    /// The range root agrees with the observed prefix.
    pub root_matches: bool,
    /// The declared runs match the maximal runs of frame types.
    pub type_runs_match: bool,
    /// The graph directory matches the written rows of the covered frames.
    /// Absent when the covered row payloads were unavailable.
    pub graph_directory_matches: Option<bool>,
    /// The pack-member locations match the covered pack directories.
    /// Absent when the covered pack payloads were unavailable.
    pub pack_members_match: Option<bool>,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct IndexStatistics {
    counts: [u64; 3],
    predicates_match: Option<bool>,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct IndexFoldClaims {
    statistics: IndexStatistics,
    content_digest: Option<Digest>,
}

impl IndexFoldClaims {
    pub(super) const fn content_digest(self) -> Option<Digest> {
        self.content_digest
    }

    pub(super) fn compare(self, counts: [u64; 3], digest: Option<Digest>) -> (bool, bool) {
        (
            self.statistics.counts == counts && self.statistics.predicates_match == Some(true),
            self.content_digest == digest,
        )
    }
}

#[derive(Debug, Default)]
pub(super) struct TypeRuns(Vec<(Option<u64>, u64)>);

impl TypeRuns {
    pub(super) fn write(&self, output: &mut impl Write) -> io::Result<()> {
        head::write_head(output, head::ARRAY, self.0.len() as u64)?;
        for &(code, count) in &self.0 {
            let code = code.ok_or_else(|| io::Error::other("a written GTS frame has no type"))?;
            head::write_head(output, head::ARRAY, 2)?;
            head::write_head(output, head::UNSIGNED, code)?;
            head::write_head(output, head::UNSIGNED, count)?;
        }
        Ok(())
    }

    pub(super) fn last_code(&self) -> Option<u64> {
        self.0.last().and_then(|(code, _)| *code)
    }

    pub(super) fn reserve_next(&mut self, frame_type: Option<u64>) -> Result<(), TryReserveError> {
        if self.0.last().is_none_or(|(code, _)| *code != frame_type) {
            self.0.try_reserve(1)?;
        }
        Ok(())
    }

    pub(super) fn record(&mut self, frame_type: Option<u64>) {
        if let Some((code, count)) = self.0.last_mut()
            && *code == frame_type
        {
            // The range has already admitted this ordinary frame.
            *count += 1;
        } else {
            self.0.push((frame_type, 1));
        }
    }

    pub(super) fn inspect(
        &self,
        frame: &FrameEnvelope<'_>,
        checked: &FrameCheck<'_>,
        registry: NonZeroU64,
        head: &Digest,
        range: &Range,
        content: Option<&IndexContent>,
    ) -> Option<Result<(IndexPrefixCheck, Option<IndexFoldClaims>), ContentError>> {
        if checked.malformed.is_some() || checked.link.state == LinkState::Broken {
            return None;
        }
        let PayloadState::Verified(payload) = &checked.payload.state else {
            return None;
        };
        Some(self.check(
            frame,
            payload,
            (registry, checked.kind == Some(FrameType::StructuralIndex)),
            head,
            range,
            content,
        ))
    }

    fn check(
        &self,
        frame: &FrameEnvelope<'_>,
        payload: &[u8],
        (registry, structural): (NonZeroU64, bool),
        head: &Digest,
        range: &Range,
        content: Option<&IndexContent>,
    ) -> Result<(IndexPrefixCheck, Option<IndexFoldClaims>), ContentError> {
        let (count, claimed_head) = frame.read_field(FrameField::Content).count_and_digest()?;
        let mut fields = Fields::new(payload);
        // A structural index states no statistics and no content digest.
        fields.record(if structural { 4 } else { 6 })?;
        let type_runs_match = self.compare(&mut fields, registry)?;
        let graph_directory_matches = check_graph_directory(&mut fields, registry, content)?;
        let statistics = if structural {
            None
        } else {
            Some(check_statistics(&mut fields, content)?)
        };
        let root = fields.fixed_bytes::<DIGEST_LENGTH>()?;
        let content_digest = if structural {
            None
        } else {
            read_content_digest(&mut fields, registry)?
        };
        let pack_members_match = check_pack_members(&mut fields, content)?;
        fields.finish()?;
        let prefix = IndexPrefixCheck {
            head_matches: count == range.count().get() - 1 && claimed_head == head,
            root_matches: *root == range.root(),
            type_runs_match,
            graph_directory_matches,
            pack_members_match,
        };
        Ok((
            prefix,
            statistics.map(|statistics| IndexFoldClaims {
                statistics,
                content_digest,
            }),
        ))
    }

    fn compare(&self, fields: &mut Fields<'_>, registry: NonZeroU64) -> Result<bool, ContentError> {
        let count = fields.array()?;
        let mut matches = count == self.0.len() as u64;
        let mut expected = self.0.iter().copied();
        for _ in 0..count {
            let (code, length) = read_type_run(fields, registry)?;
            matches &= expected.next() == Some((Some(code), length));
        }
        Ok(matches)
    }
}

pub(super) fn read_type_run(
    fields: &mut Fields<'_>,
    registry: NonZeroU64,
) -> Result<(u64, u64), ContentError> {
    fields.record(2)?;
    let code = index_frame_type(fields, registry, true)?;
    Ok((code, fields.uint()?))
}

/// A future frame type can stand in the observed type runs of an index.
fn index_frame_type(
    fields: &mut Fields<'_>,
    registry: NonZeroU64,
    type_run: bool,
) -> Result<u64, ContentError> {
    let offset = fields.offset();
    let code = fields.uint()?;
    let known = FrameType::from_registry(code, registry);
    if let Some(reason) = FrameType::registry_error(code, known, registry) {
        return Err(WireError::new(reason, offset).into());
    }
    if known.is_none() && !type_run {
        return Err(ContentError::UnknownEnumeration { code, offset });
    }
    Ok(code)
}

pub(super) fn check_statistics(
    fields: &mut Fields<'_>,
    content: Option<&IndexContent>,
) -> Result<IndexStatistics, WireError> {
    fields.record(4)?;
    let counts = [fields.uint()?, fields.uint()?, fields.uint()?];
    let entries = fields.array()?;
    let mut matches = true;
    let mut last = None;
    let mut total = 0;
    for _ in 0..entries {
        fields.record(2)?;
        let predicate = fields.uint()?;
        let rows = u128::from(fields.uint()?);
        matches &= rows != 0
            && last.is_none_or(|last| last < predicate)
            && content.is_some_and(|content| content.predicate_rows(predicate) == rows);
        last = Some(predicate);
        // The encoded array has at most u64 entries of at most u64 rows.
        total += rows;
    }
    Ok(IndexStatistics {
        counts,
        // Positive exact counts for distinct keys plus the exact total
        // prove that the list omitted no predicate.
        predicates_match: content.map(|content| matches && content.total_predicate_rows() == total),
    })
}

pub(super) fn read_content_digest(
    fields: &mut Fields<'_>,
    registry: NonZeroU64,
) -> Result<Option<Digest>, ContentError> {
    Ok(match fields.option_shape()? {
        OptionShape::Absent => None,
        OptionShape::Present => Some(*fields.fixed_bytes::<DIGEST_LENGTH>()?),
        OptionShape::Unknown {
            code, tag_offset, ..
        } if code != 0 && registry.get() > REGISTRY_VERSION => {
            return Err(ContentError::UnknownEnumeration {
                code,
                offset: tag_offset,
            });
        }
        OptionShape::Unknown { tag_offset, .. } => {
            return Err(WireError::new(MalformedReason::UnregisteredValue, tag_offset).into());
        }
    })
}

/// An accelerator item outside the frame chain and parity stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum IndexStorageItem {
    /// The list of encoded lengths of earlier items.
    Offsets,
    /// The distance back to the closing index.
    Locator,
    /// The distance to the opener of the dedicated snapshot publication.
    SnapshotLocator,
}

/// A storage accelerator's claim or placement failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum IndexStorageProblem {
    /// The claim differs from the observed item lengths or index location.
    ClaimMismatch,
    /// The item is out of order or repeated within its segment.
    Misplaced,
    /// A placed item breaks its wire grammar.
    Malformed(WireError),
}

impl purrdf_hash::error::StructuredError for IndexStorageItem {
    purrdf_hash::error_visit! {
        Offsets => "gts-v2-index-storage-offsets" {},
        Locator => "gts-v2-index-storage-locator" {},
        SnapshotLocator => "gts-v2-index-storage-snapshot-locator" {},

    }
}

impl purrdf_hash::error::StructuredError for IndexStorageProblem {
    purrdf_hash::error_visit! {
        ClaimMismatch => "gts-v2-index-storage-claim-mismatch" {},
        Misplaced => "gts-v2-index-storage-misplaced" {},
        Malformed(cause) => "gts-v2-index-storage-malformed" { "cause" => Cause(cause) },
    }
}

impl IndexStorageProblem {
    /// P1-17 assigns a wire grammar finding to misplaced closing items.
    pub(super) const fn malformed(self) -> bool {
        matches!(self, Self::Misplaced | Self::Malformed(_))
    }
}

/// A diagnostic for an offsets item or locator read in segment order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct IndexStorageFinding {
    /// File-relative segment ordinal.
    pub segment: u64,
    /// Item position within the segment, counting the opener as zero.
    pub position: u64,
    /// Physical offset of the accelerator item.
    pub offset: usize,
    /// Number of encoded bytes in the closing hint.
    pub length: usize,
    /// The accelerator that produced this diagnostic.
    pub item: IndexStorageItem,
    /// The claim or placement failure.
    pub problem: IndexStorageProblem,
}

impl purrdf_hash::error::StructuredError for IndexStorageFinding {
    purrdf_hash::error_visit! {
        @record self {segment,position,offset,length,item,problem} => "gts-v2-index-storage-finding" {
            "segment" => Unsigned(u128::from(self.segment)), "position" => Unsigned(u128::from(self.position)),
            "offset" => ByteCount(self.offset as u128), "length" => ByteCount(self.length as u128),
            "item" => Record(&self.item), "problem" => Cause(&self.problem),
        }
    }
}

struct StorageClaim {
    offset: usize,
    length: usize,
    position: usize,
    item: IndexStorageItem,
    claim: Result<bool, WireError>,
}

#[derive(Default)]
pub(super) struct StorageIndex {
    last_index: Option<usize>,
    claims: Vec<StorageClaim>,
}

impl StorageIndex {
    pub(super) const fn has_hints(&self) -> bool {
        !self.claims.is_empty()
    }

    pub(super) const fn closing_index(&mut self, offset: usize) {
        self.last_index = Some(offset);
    }

    pub(super) fn locator_matches(&self, offset: usize, distance: u64) -> bool {
        self.last_index
            .is_some_and(|start| (offset - start) as u64 == distance)
    }

    pub(super) fn observe(
        &mut self,
        offset: usize,
        length: usize,
        position: usize,
        item: IndexStorageItem,
        claim: Result<bool, WireError>,
    ) -> Result<(), TryReserveError> {
        push(
            &mut self.claims,
            StorageClaim {
                offset,
                length,
                position,
                item,
                claim,
            },
        )
    }

    pub(super) fn finish(
        &self,
        segment: u64,
        item_count: usize,
        findings: &mut Vec<IndexStorageFinding>,
    ) -> Result<(), TryReserveError> {
        let last_position = item_count - 1;
        let last_item_is_locator = self.claims.last().is_some_and(|claim| {
            claim.position == last_position && claim.item == IndexStorageItem::Locator
        });
        let mut locator_seen = false;
        for (index, claim) in self.claims.iter().enumerate() {
            let last = claim.position == last_position;
            let placed = match claim.item {
                IndexStorageItem::Offsets => {
                    index == 0
                        && (last
                            || (last_item_is_locator
                                && last_position.checked_sub(1) == Some(claim.position)))
                }
                IndexStorageItem::SnapshotLocator => {
                    locator_seen = true;
                    last && index == 0 && claim.position == super::snapshot::LOCATOR_POSITION
                }
                IndexStorageItem::Locator => {
                    let placed = last && !locator_seen;
                    locator_seen = true;
                    placed
                }
            };
            let problem = if !placed {
                IndexStorageProblem::Misplaced
            } else {
                match claim.claim {
                    Ok(true) => continue,
                    Ok(false) => IndexStorageProblem::ClaimMismatch,
                    Err(error) => IndexStorageProblem::Malformed(error),
                }
            };
            push(
                findings,
                IndexStorageFinding {
                    segment,
                    position: claim.position as u64,
                    offset: claim.offset,
                    length: claim.length,
                    item: claim.item,
                    problem,
                },
            )?;
        }
        Ok(())
    }
}
