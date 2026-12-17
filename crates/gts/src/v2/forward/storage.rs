// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::collections::TryReserveError;

use crate::v2::fields::push;
use crate::v2::{FrameType, IndexStorageItem, IndexStorageProblem, Item, ItemKind, WireError};

use super::offsets::{LengthView, ProfileLength};

#[derive(Clone, Copy, Debug)]
pub(super) enum Claim {
    Offsets(Result<bool, WireError>),
    Locator(Result<u64, WireError>),
    SnapshotLocator(Result<u64, WireError>),
}

impl Claim {
    pub(super) fn malformed(self) -> bool {
        matches!(
            self,
            Self::Offsets(Err(_)) | Self::Locator(Err(_)) | Self::SnapshotLocator(Err(_))
        )
    }
}

/// Placement, grammar or comparison finding for a closing hint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Finding {
    /// Closing hint kind.
    pub item: IndexStorageItem,
    /// Item position within the segment, counting the opener as zero.
    pub position: u64,
    /// File-relative byte offset.
    pub offset: u64,
    /// Number of encoded bytes in the closing hint.
    pub length: u64,
    /// Result of checking the hint.
    pub problem: IndexStorageProblem,
}

#[derive(Debug)]
pub(super) struct Storage<'a> {
    preceding_lengths: LengthView<'a>,
    lengths: LengthList,
    first_pending_span_item: Option<usize>,
    borrowed_span_item: Option<(usize, u64)>,
    last_index: Option<u64>,
    saw_hint: bool,
    saw_locator: bool,
    offsets: Option<Hint>,
    locator: Option<(IndexStorageItem, Hint)>,
    pub(super) snapshot: crate::v2::snapshot::ObservedClose,
}

#[derive(Debug)]
enum LengthList {
    Plain(Vec<u64>),
    Stream(Vec<ProfileLength>),
}

impl LengthList {
    const fn new(stream: bool) -> Self {
        if stream {
            Self::Stream(Vec::new())
        } else {
            Self::Plain(Vec::new())
        }
    }

    const fn view(&self) -> LengthView<'_> {
        match self {
            Self::Plain(lengths) => LengthView::Plain(lengths.as_slice()),
            Self::Stream(lengths) => LengthView::Stream(lengths.as_slice()),
        }
    }

    fn push(&mut self, length: u64) -> Result<(), TryReserveError> {
        match self {
            Self::Plain(lengths) => push(lengths, length),
            Self::Stream(lengths) => push(
                lengths,
                ProfileLength {
                    length,
                    missing_spans: 0,
                },
            ),
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Hint {
    position: u64,
    offset: u64,
    length: u64,
    problem: Option<IndexStorageProblem>,
}

impl Hint {
    fn new(position: u64, offset: u64, length: u64, claim: Result<bool, WireError>) -> Self {
        let problem = match claim {
            Ok(true) => None,
            Ok(false) => Some(IndexStorageProblem::ClaimMismatch),
            Err(cause) => Some(IndexStorageProblem::Malformed(cause)),
        };
        Self {
            position,
            offset,
            length,
            problem,
        }
    }

    fn finding(self, item: IndexStorageItem) -> Option<Finding> {
        Some(Finding {
            item,
            position: self.position,
            offset: self.offset,
            length: self.length,
            problem: self.problem?,
        })
    }
}

impl Storage<'_> {
    pub(super) fn new(length: u64, stream: bool) -> Result<Self, TryReserveError> {
        let mut lengths = LengthList::new(stream);
        lengths.push(length)?;
        Ok(Self {
            preceding_lengths: LengthView::Plain(&[]),
            lengths,
            first_pending_span_item: None,
            borrowed_span_item: None,
            last_index: None,
            saw_hint: false,
            saw_locator: false,
            offsets: None,
            locator: None,
            snapshot: crate::v2::snapshot::ObservedClose::default(),
        })
    }

    pub(super) fn frame(
        &mut self,
        offset: u64,
        length: u64,
        kind: Option<FrameType>,
        mut emit: impl FnMut(Finding),
    ) -> Result<(), TryReserveError> {
        self.lengths.push(length)?;
        self.advance(None, &mut emit);
        if kind.is_some_and(FrameType::is_closing_index) {
            self.last_index = Some(offset);
        }
        Ok(())
    }

    pub(super) fn item(
        &mut self,
        offset: u64,
        item: Item<'_>,
        kind: ItemKind,
        emit: impl FnMut(Finding),
    ) -> Result<(), TryReserveError> {
        let claim = match kind {
            ItemKind::Offsets => Claim::Offsets(
                item.offsets_match_wire(
                    self.preceding_lengths
                        .iter()
                        .chain(self.lengths.view().iter()),
                ),
            ),
            ItemKind::Locator => Claim::Locator(item.locator_distance()),
            ItemKind::SnapshotLocator => Claim::SnapshotLocator(item.snapshot_distance()),
            _ => return self.frame(offset, item.bytes().len() as u64, None, emit),
        };
        self.hint(offset, item.bytes().len() as u64, claim, emit)
    }

    pub(super) fn hint(
        &mut self,
        offset: u64,
        length: u64,
        claim: Claim,
        mut emit: impl FnMut(Finding),
    ) -> Result<(), TryReserveError> {
        let position = (self.preceding_lengths.len() + self.lengths.view().len()) as u64;
        self.lengths.push(length)?;
        let item = match claim {
            Claim::Offsets(_) => IndexStorageItem::Offsets,
            Claim::Locator(_) => IndexStorageItem::Locator,
            Claim::SnapshotLocator(_) => IndexStorageItem::SnapshotLocator,
        };
        self.advance(Some(item), &mut emit);
        match claim {
            Claim::Offsets(claim) if !self.saw_hint => {
                self.offsets = Some(Hint::new(position, offset, length, claim));
            }
            Claim::Locator(distance) if !self.saw_locator => {
                let claim = distance.map(|distance| {
                    self.last_index.and_then(|index| offset.checked_sub(index)) == Some(distance)
                });
                self.locator = Some((item, Hint::new(position, offset, length, claim)));
            }
            Claim::SnapshotLocator(distance)
                if !self.saw_hint && position == crate::v2::snapshot::LOCATOR_POSITION as u64 =>
            {
                let claim =
                    distance.map(|back| self.snapshot.locate(offset, position, back).is_ok());
                self.locator = Some((item, Hint::new(position, offset, length, claim)));
            }
            _ => emit(misplaced(item, position, offset, length)),
        }
        self.saw_hint = true;
        self.saw_locator |= item != IndexStorageItem::Offsets;
        Ok(())
    }

    /// Key an unresolved opaque item's span count by its length-list slot.
    /// The forward cursor needs no separately retained result history.
    pub(super) fn hold_missing_spans(&mut self, (position, count): (u64, u64)) {
        // The cadence only refers to items already admitted to the length list.
        let index = position as usize;
        let prefix = self.preceding_lengths.len();
        if let LengthList::Stream(lengths) = &mut self.lengths {
            if index < prefix {
                // Only the last reaching item can be changed by a projection.
                debug_assert!(self.borrowed_span_item.is_none());
                self.borrowed_span_item = Some((index, count));
            } else {
                lengths[index - prefix].missing_spans = count;
            }
            self.first_pending_span_item.get_or_insert(index);
        }
    }

    pub(super) fn due_spans(&mut self, mut report: impl FnMut(u64, u64)) {
        let Some(start) = self.first_pending_span_item.take() else {
            return;
        };
        let prefix = self.preceding_lengths.len();
        let own = self.lengths.view();
        let updated = self.borrowed_span_item.take();
        for index in start..prefix + own.len() {
            let stored = if index < prefix {
                self.preceding_lengths.missing_spans(index)
            } else {
                own.missing_spans(index - prefix)
            };
            let count = updated
                .filter(|(at, _)| index == *at)
                .map_or(stored, |(_, count)| count);
            if count != 0 {
                report(index as u64, count);
            }
        }
    }

    /// Whether the last hint is a placed locator whose distance names the
    /// segment's last index frame. Only such a locator closes the segment.
    pub(super) fn closed_by_locator(&self) -> bool {
        self.locator
            .is_some_and(|(item, hint)| item == IndexStorageItem::Locator && hint.problem.is_none())
    }

    pub(super) fn findings(&self) -> [Option<Finding>; 2] {
        [
            self.offsets
                .and_then(|hint| hint.finding(IndexStorageItem::Offsets)),
            self.locator.and_then(|hint| hint.1.finding(hint.0)),
        ]
    }

    /// A complete following frame makes both closing hints misplaced,
    /// even while the frame's link is waiting for its witness.
    pub(super) fn findings_before_frame_settles(&self) -> [Option<Finding>; 2] {
        [
            self.offsets.map(|hint| {
                misplaced(
                    IndexStorageItem::Offsets,
                    hint.position,
                    hint.offset,
                    hint.length,
                )
            }),
            self.locator
                .map(|(item, hint)| misplaced(item, hint.position, hint.offset, hint.length)),
        ]
    }

    fn advance(&mut self, next: Option<IndexStorageItem>, mut emit: impl FnMut(Finding)) {
        let locator = self.locator.take();
        if (next != Some(IndexStorageItem::Locator) || locator.is_some())
            && let Some(offsets) = self.offsets.take()
        {
            emit(misplaced(
                IndexStorageItem::Offsets,
                offsets.position,
                offsets.offset,
                offsets.length,
            ));
        }
        if let Some((item, hint)) = locator {
            emit(misplaced(item, hint.position, hint.offset, hint.length));
        }
    }
}

impl Storage<'static> {
    pub(super) fn snapshot(&self) -> Storage<'_> {
        Storage {
            preceding_lengths: self.lengths(),
            lengths: LengthList::new(matches!(self.lengths, LengthList::Stream(_))),
            first_pending_span_item: self.first_pending_span_item,
            borrowed_span_item: None,
            last_index: self.last_index,
            saw_hint: self.saw_hint,
            saw_locator: self.saw_locator,
            offsets: self.offsets,
            locator: self.locator,
            snapshot: self.snapshot,
        }
    }

    pub(super) const fn lengths(&self) -> LengthView<'_> {
        self.lengths.view()
    }
}

fn misplaced(item: IndexStorageItem, position: u64, offset: u64, length: u64) -> Finding {
    Finding {
        item,
        position,
        offset,
        length,
        problem: IndexStorageProblem::Misplaced,
    }
}

#[cfg(test)]
mod tests {
    use core::num::NonZeroU64;

    use crate::v2::FrameField;

    use super::*;

    #[test]
    fn valid_storage_claims_become_misplaced_when_the_segment_grows() {
        let bytes = include_bytes!("../../../tests/fixtures/v2/P7/idx-suppress.true.bin");
        let first = Item::first(bytes).unwrap().unwrap();
        let mut at = first.bytes().len();
        let mut storage = Storage::new(at as u64, false).unwrap();
        let mut observed = Vec::new();
        let mut hints = Vec::new();
        while at < bytes.len() {
            let item = Item::first(&bytes[at..]).unwrap().unwrap();
            let kind = item.classify(NonZeroU64::MIN).unwrap();
            if let Some(frame) = item.frame().unwrap() {
                let code = frame.read_field(FrameField::FrameType).uint().unwrap();
                storage
                    .frame(
                        at as u64,
                        item.bytes().len() as u64,
                        FrameType::from_code(code),
                        |finding| observed.push(finding),
                    )
                    .unwrap();
            } else {
                hints.push((
                    storage.lengths().len() as u64,
                    at as u64,
                    item.bytes().len() as u64,
                ));
                storage
                    .item(at as u64, item, kind, |finding| observed.push(finding))
                    .unwrap();
            }
            at += item.bytes().len();
        }
        assert_eq!(observed, [] as [Finding; 0]);
        assert_eq!(storage.findings(), [None; 2]);
        assert_eq!(hints.len(), 2);
        storage
            .frame(at as u64, 1, None, |finding| observed.push(finding))
            .unwrap();
        assert_eq!(
            observed,
            [
                Finding {
                    item: IndexStorageItem::Offsets,
                    position: hints[0].0,
                    offset: hints[0].1,
                    length: hints[0].2,
                    problem: IndexStorageProblem::Misplaced
                },
                Finding {
                    item: IndexStorageItem::Locator,
                    position: hints[1].0,
                    offset: hints[1].1,
                    length: hints[1].2,
                    problem: IndexStorageProblem::Misplaced
                },
            ]
        );
    }
}
