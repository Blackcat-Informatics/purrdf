// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use core::fmt;
use core::ops::Range;
use std::collections::{TryReserveError, VecDeque};

use purrdf_lex::cbor::StructuralError;

use crate::v2::fields::push;
use crate::v2::forward::OpenerState;
use crate::v2::index::IndexFoldClaims;
use crate::v2::{FrameWireResult, Header, Item, SignatureInputs};

use super::state::ReadPoint;
use super::{
    FramingDamage, GraphReader, HeldItems, RdfGraph, ReadError, ReadFailure, ResyncReach, Segment,
    decode_opener,
};

enum CachedNext<'a> {
    Unchecked,
    Delimited(Option<Item<'a>>),
    Framing(usize, StructuralError),
    Depth(usize, usize, usize, StructuralError),
    ItemCapacity(super::ItemRefusal),
}

struct Lookahead<'a> {
    complete: VecDeque<Item<'a>>,
    complete_end: usize,
    next: CachedNext<'a>,
    region_counted: bool,
}

impl<'a> Lookahead<'a> {
    fn capture(items: &HeldItems<'a>, ordinal: u64, opener: usize) -> Result<Self, ReadError> {
        let next = match &items.next {
            None => CachedNext::Unchecked,
            Some(Ok(item)) => CachedNext::Delimited(*item),
            Some(Err(error)) => match &error.failure {
                ReadFailure::Framing(cause) => CachedNext::Framing(error.offset, cause.clone()),
                ReadFailure::ItemDepth {
                    required,
                    limit,
                    cause,
                } => CachedNext::Depth(error.offset, *required, *limit, cause.clone()),
                ReadFailure::ItemCapacity {
                    limit,
                    boundary,
                    length,
                } => CachedNext::ItemCapacity(super::ItemRefusal {
                    offset: error.offset,
                    limit: *limit,
                    boundary: *boundary,
                    length: *length,
                    nesting: false,
                }),
                _ => {
                    return Err(ReadError {
                        offset: error.offset,
                        failure: ReadFailure::SegmentOwnFold(ordinal),
                    });
                }
            },
        };
        Ok(Self {
            complete: copy_items(&items.complete).map_err(|cause| ReadError {
                offset: opener,
                failure: cause.into(),
            })?,
            complete_end: items.complete_end,
            next,
            region_counted: items.region_counted,
        })
    }

    fn restore(&self) -> Result<HeldItems<'a>, TryReserveError> {
        let next = match &self.next {
            CachedNext::Unchecked => None,
            CachedNext::Delimited(item) => Some(Ok(*item)),
            CachedNext::Framing(offset, cause) => Some(Err(ReadError {
                offset: *offset,
                failure: ReadFailure::Framing(cause.clone()),
            })),
            CachedNext::Depth(offset, required, limit, cause) => Some(Err(ReadError {
                offset: *offset,
                failure: ReadFailure::ItemDepth {
                    required: *required,
                    limit: *limit,
                    cause: cause.clone(),
                },
            })),
            CachedNext::ItemCapacity(item) => Some(Err((*item).into())),
        };
        Ok(HeldItems {
            complete: copy_items(&self.complete)?,
            complete_end: self.complete_end,
            next,
            region_counted: self.region_counted,
        })
    }
}

fn copy_items<'a>(source: &VecDeque<Item<'a>>) -> Result<VecDeque<Item<'a>>, TryReserveError> {
    let mut complete = VecDeque::new();
    complete.try_reserve_exact(source.len())?;
    complete.extend(source.iter().copied());
    Ok(complete)
}

pub(in crate::v2) struct OwnSegment<'a> {
    pub(in crate::v2) ordinal: u64,
    opener: Range<usize>,
    end: usize,
    reach: ResyncReach,
    point: ReadPoint<'a>,
    lookahead: Lookahead<'a>,
    wire: Range<usize>,
    size: u128,
}

/// Original extent and accepted opener evidence of a whole-read segment.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SegmentExtent {
    /// Zero-based segment ordinal.
    pub ordinal: u64,
    /// File-relative byte range counted in the segment's P7 length.
    pub bytes: Range<usize>,
    /// Admitted opener fields or a wire error, absent if classification failed.
    pub opener: Option<OpenerState>,
}

impl<'a> OwnSegment<'a> {
    pub(in crate::v2) const fn offset(&self) -> usize {
        self.opener.start
    }

    pub(in crate::v2) fn input(&self, original: &RdfGraph<'a>) -> Option<(usize, &'a [u8])> {
        let bytes = original
            .state_source
            .input()?
            .get(self.opener.start..self.end)?;
        Some((self.opener.start, bytes))
    }

    pub(in crate::v2) fn fold(&self, original: &RdfGraph<'a>) -> Result<RdfGraph<'a>, ReadError> {
        let offset = self.opener.start;
        let missing = || ReadError {
            offset,
            failure: ReadFailure::MissingContent,
        };
        let input = original.state_source.input().ok_or_else(missing)?;
        let signatures = SignatureInputs::default();
        let mut reader = self
            .point
            .reader(input, &signatures, self.ordinal)
            .map_err(|e| ReadError {
                offset,
                failure: e.into(),
            })?;
        reader.stop_after_segment = true;
        let opener = reader
            .delimit_item(self.opener.end, offset)?
            .ok_or_else(missing)?;
        let header = decode_opener(opener).map_err(|failure| ReadError { offset, failure })?;
        let segment =
            reader.open_segment(header, self.opener.clone(), None, self.reach, reader.items)?;
        let items = self.lookahead.restore().map_err(|error| ReadError {
            offset,
            failure: error.into(),
        })?;
        let folded = reader.read_segment(segment, offset, self.opener.end, items)?;
        if folded.labelling_size() != Some(self.size)
            || original.frame_wire.get(self.wire.clone()) != Some(folded.frame_wire.as_slice())
            || original.ordinary_folds.get(self.wire.clone())
                != Some(folded.ordinary_folds.as_slice())
        {
            return Err(ReadError {
                offset,
                failure: ReadFailure::SegmentOwnFold(self.ordinal),
            });
        }
        Ok(folded)
    }
}

impl RdfGraph<'_> {
    /// Compare storage on a labelled whole read using the P7 §4.4 reference encoder.
    ///
    /// Use the original unmodified read. The caller must supply the x86-64
    /// libzstd 1.5.7 one-shot encoder with level 12 and window log 26.
    /// Every other parameter stays at its default. Leave this method uncalled
    /// on hosts without that encoder. A byte difference changes only the
    /// storage level. Access, read and capacity refusals keep precedence.
    /// Each comparison is local to one segment. Check file eligibility
    /// separately with [`Self::require_current_registry`].
    ///
    /// # Errors
    /// Returns an opener error if a pending claim lacks a registry 3
    /// header. A missing report, resource failure or encoder error also
    /// leaves every segment result unchanged.
    pub fn check_reference_storage(
        &mut self,
        mut encode: impl FnMut(&[u8]) -> std::io::Result<Vec<u8>>,
    ) -> Result<(), crate::v2::ReadLabellingError> {
        use crate::v2::writer::storage::{Comparison, reconstruct};
        use crate::v2::{CanonicalStorageCheck as Check, ReadLabellingError as Error};

        let labels = self.read_labelling().ok_or(Error::MissingFold)?;
        let pending = labels
            .segments
            .iter()
            .enumerate()
            .filter(|(_, label)| label.canonical.storage == Check::EncoderNotHeld);
        let mut results = Vec::new();
        let mut segments = self.own_segments.iter();
        for (index, label) in pending {
            let segment = segments
                .find(|s| s.ordinal == label.segment)
                .ok_or(Error::MissingFold)?;
            let source = segment.input(self).ok_or(Error::MissingFold)?;
            let frames = self
                .frame_wire
                .get(segment.wire.clone())
                .ok_or(Error::MissingFold)?;
            let mut comparison = Comparison(Some(source.1));
            let complete = reconstruct(source, frames, &mut encode, &mut comparison)?;
            let verdict = if complete && comparison.0 == Some(&[]) {
                Check::Verified
            } else {
                Check::Differs
            };
            push(&mut results, (index, verdict)).map_err(Error::Resource)?;
        }
        let labels = self.read_labelling.as_mut().ok_or(Error::MissingFold)?;
        for (index, verdict) in results {
            labels.segments[index].canonical.storage = verdict;
        }
        Ok(())
    }

    /// The only walked segment covers the complete original file fold.
    pub(in crate::v2) fn has_single_unreplayed_fold(&self) -> bool {
        let [segment] = self.own_segments.0.as_slice() else {
            return false;
        };
        // The initial replay checkpoint has no earlier definitions to exclude.
        // Exact byte and wire coverage rule out any separately walked material.
        segment.ordinal == 0
            && matches!(segment.reach, ResyncReach::Walked)
            && segment.opener.start == 0
            && self
                .state_source
                .input()
                .is_some_and(|input| segment.end == input.len())
            && segment.wire == (0..self.frame_wire.len())
            && segment.wire == (0..self.ordinary_folds.len())
            && self.labelling_size() == Some(segment.size)
            && self.skipped_segments.is_empty()
            && self.left_out == 0
            && self.first_content_omission.is_none()
            && self.first_incomplete_blob.is_none()
            && self.annotation_width_offset.is_none()
            && self.item_refusal.is_none()
            && self.source_read_failure().is_none()
            && self.framing_tail.is_none()
            && self.resynchronizations.is_empty()
            && self.parity_recoveries.is_empty()
            && self.recovery_refusal.is_none()
    }

    /// P7 segment ordinals and byte ranges in file order, including unreadable
    /// openers. Torn bytes and the suffix left unread at the item limit are
    /// excluded. Undelimitable regions within a segment are included.
    pub fn segment_extents(&self) -> impl Iterator<Item = (u64, Range<usize>)> + '_ {
        self.segments_with_extents()
            .map(|segment| (segment.ordinal, segment.bytes))
    }

    /// Native opener observations and P7 segment extents, in file order.
    pub fn segments_with_extents(&self) -> impl Iterator<Item = SegmentExtent> + '_ {
        let mut readable = self
            .readable_openers
            .iter()
            .map(|(ordinal, extent, state)| (*ordinal, extent.start, Some(*state)))
            .peekable();
        let mut skipped = self
            .skipped_segments
            .iter()
            .map(|segment| (segment.ordinal, segment.opener.offset, segment.state))
            .peekable();
        let mut next_opener = move || match (readable.peek(), skipped.peek()) {
            (Some((left, ..)), Some((right, ..))) if right < left => skipped.next(),
            (Some(_), _) => readable.next(),
            _ => skipped.next(),
        };
        let mut current = next_opener();
        let mut recoveries = self.resynchronizations.iter().peekable();
        let last_end = if let Some(refusal) = self.item_refusal {
            refusal.boundary
        } else if let Some((_, admitted_end)) = self.failed_source {
            admitted_end
        } else if let Some(damage) = self.framing_tail {
            damage.offset()
        } else {
            self.state_source.input().map_or(0, <[u8]>::len)
        };
        core::iter::from_fn(move || {
            let (ordinal, start, opener) = current?;
            current = next_opener();
            let end = current.map_or(last_end, |(_, next, _)| {
                while recoveries
                    .next_if(|recovery| recovery.offset < next)
                    .is_some()
                {}
                match recoveries.next_if(|recovery| recovery.offset == next) {
                    Some(recovery) => match recovery.damage {
                        Some(FramingDamage::TornTail { offset, .. }) => offset,
                        _ => next,
                    },
                    None => next,
                }
            });
            Some(SegmentExtent {
                ordinal,
                bytes: start..end,
                opener,
            })
        })
    }

    /// File ordinal containing a finding, including unreadable segment openers.
    pub(in crate::v2) fn segment_at_offset(&self, offset: usize) -> Option<usize> {
        let readable = self
            .own_segments
            .0
            .partition_point(|segment| segment.opener.start <= offset);
        let skipped = self
            .skipped_segments
            .partition_point(|segment| segment.opener.offset <= offset);
        (readable + skipped).checked_sub(1)
    }

    pub(in crate::v2) fn own_closing_index(&self) -> Option<(usize, IndexFoldClaims)> {
        let last = admitted_closing_index_frame(&self.frame_wire, &self.ordinary_folds)?;
        let at = self
            .index_checks
            .binary_search_by_key(&last.offset, |check| check.offset)
            .ok()?;
        let index = &self.index_checks[at];
        index.prefix.as_ref().ok()?;
        Some((last.offset, index.fold_claims?))
    }
}

pub(super) fn admitted_closing_index_frame<'a>(
    frames: &'a [FrameWireResult],
    ordinary_folds: &[Option<bool>],
) -> Option<&'a FrameWireResult> {
    let mut ordinary = frames
        .iter()
        .zip(ordinary_folds)
        .rev()
        .filter_map(|(frame, admission)| admission.map(|admission| (frame, admission)));
    let (last, _) = ordinary.next()?;
    (last.closing_index && ordinary.all(|(_, admitted)| admitted)).then_some(last)
}

#[derive(Default)]
pub(super) struct OwnSegments<'a>(Vec<OwnSegment<'a>>);

impl fmt::Debug for OwnSegments<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OwnSegments")
            .field("segments", &self.0.len())
            .finish()
    }
}

impl<'a> OwnSegments<'a> {
    pub(super) fn finish(&mut self, ordinal: u64, size: u128, wire_end: usize, end: usize) {
        if let Some(segment) = self
            .0
            .last_mut()
            .filter(|segment| segment.ordinal == ordinal)
        {
            segment.size = size;
            segment.wire.end = wire_end;
            segment.end = end;
        }
    }

    pub(in crate::v2) fn iter(&self) -> impl ExactSizeIterator<Item = &OwnSegment<'a>> {
        self.0.iter()
    }
}

impl<'a> GraphReader<'a, '_> {
    pub(super) fn remember_own_segment(
        &mut self,
        segment: Option<&Segment<'a>>,
        header: Header<'_>,
        opener: Range<usize>,
        reach: ResyncReach,
        items: &HeldItems<'a>,
    ) -> Result<(), ReadError> {
        let Some(segment) = segment.filter(|_| self.graph.state_source.input().is_some()) else {
            return Ok(());
        };
        let error = |cause: TryReserveError| ReadError {
            offset: opener.start,
            failure: cause.into(),
        };
        // Report the opener even if an item ceiling later discards this
        // segment's replay checkpoint and the file's fold.
        push(
            &mut self.graph.readable_openers,
            (
                segment.file_ordinal,
                opener.clone(),
                OpenerState::from_header(header),
            ),
        )
        .map_err(error)?;
        if self.source_failure.is_some() {
            return Ok(());
        }
        let wire = self.graph.frame_wire.len();
        let segment = OwnSegment {
            ordinal: segment.file_ordinal,
            opener: opener.clone(),
            end: opener.end,
            reach,
            point: ReadPoint::capture(self, self.items).map_err(error)?,
            lookahead: Lookahead::capture(items, segment.file_ordinal, opener.start)?,
            wire: wire..wire,
            size: 0,
        };
        push(&mut self.graph.own_segments.0, segment).map_err(error)
    }
}
