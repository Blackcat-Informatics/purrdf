// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::collections::TryReserveError;

use crate::v2::fields::push;
use crate::v2::{FrameType, IndexStorageItem, IndexStorageProblem, Item, ItemKind, WireError};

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
    preceding_lengths: &'a [u64],
    lengths: Vec<u64>,
    last_index: Option<u64>,
    saw_hint: bool,
    saw_locator: bool,
    offsets: Option<Hint>,
    locator: Option<(IndexStorageItem, Hint)>,
    pub(super) snapshot: crate::v2::snapshot::ObservedClose,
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
    pub(super) fn new(length: u64) -> Result<Self, TryReserveError> {
        let mut lengths = Vec::new();
        push(&mut lengths, length)?;
        Ok(Self {
            preceding_lengths: &[],
            lengths,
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
        self.lengths.try_reserve(1)?;
        self.advance(None, &mut emit);
        if kind == Some(FrameType::Index) {
            self.last_index = Some(offset);
        }
        self.lengths.push(length);
        Ok(())
    }

    pub(super) fn item(
        &mut self,
        offset: u64,
        item: Item<'_>,
        kind: ItemKind,
        emit: impl FnMut(Finding),
    ) -> Result<(), TryReserveError> {
        let claim =
            match kind {
                ItemKind::Offsets => Claim::Offsets(item.offsets_match_wire(
                    self.preceding_lengths.iter().chain(&self.lengths).copied(),
                )),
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
        self.lengths.try_reserve(1)?;
        let item = match claim {
            Claim::Offsets(_) => IndexStorageItem::Offsets,
            Claim::Locator(_) => IndexStorageItem::Locator,
            Claim::SnapshotLocator(_) => IndexStorageItem::SnapshotLocator,
        };
        self.advance(Some(item), &mut emit);
        let position = (self.preceding_lengths.len() + self.lengths.len()) as u64;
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
        self.lengths.push(length);
        Ok(())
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
            lengths: Vec::new(),
            last_index: self.last_index,
            saw_hint: self.saw_hint,
            saw_locator: self.saw_locator,
            offsets: self.offsets,
            locator: self.locator,
            snapshot: self.snapshot,
        }
    }

    pub(super) fn lengths(&self) -> &[u64] {
        &self.lengths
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
        let mut storage = Storage::new(at as u64).unwrap();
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
