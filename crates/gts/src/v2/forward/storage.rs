// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::collections::TryReserveError;

use crate::v2::fields::push;
use crate::v2::{FrameType, IndexStorageItem, IndexStorageProblem, Item, ItemKind, WireError};

/// Placement, grammar or comparison finding for a closing hint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Finding {
    /// Closing hint kind.
    pub item: IndexStorageItem,
    /// File-relative byte offset.
    pub offset: u64,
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
    locator: Option<Hint>,
}

#[derive(Clone, Copy, Debug)]
struct Hint {
    offset: u64,
    problem: Option<IndexStorageProblem>,
}

impl Hint {
    fn new(offset: u64, claim: Result<bool, WireError>) -> Self {
        let problem = match claim {
            Ok(true) => None,
            Ok(false) => Some(IndexStorageProblem::ClaimMismatch),
            Err(cause) => Some(IndexStorageProblem::Malformed(cause)),
        };
        Self { offset, problem }
    }

    fn finding(self, item: IndexStorageItem) -> Option<Finding> {
        Some(Finding {
            item,
            offset: self.offset,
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
        mut emit: impl FnMut(Finding),
    ) -> Result<(), TryReserveError> {
        if kind == ItemKind::Offsets {
            let claim = item
                .offsets_match_wire(self.preceding_lengths.iter().chain(&self.lengths).copied());
            return self.offsets(offset, item.bytes().len() as u64, claim, emit);
        }
        self.lengths.try_reserve(1)?;
        let hint = (kind == ItemKind::Locator).then_some(IndexStorageItem::Locator);
        self.advance(hint, &mut emit);
        if let Some(hint) = hint {
            let placed = !self.saw_locator;
            self.saw_locator = true;
            if placed {
                let claim = item.locator_distance().map(|distance| {
                    self.last_index.and_then(|index| offset.checked_sub(index)) == Some(distance)
                });
                self.locator = Some(Hint::new(offset, claim));
            } else {
                emit(misplaced(hint, offset));
            }
            self.saw_hint = true;
        }
        self.lengths.push(item.bytes().len() as u64);
        Ok(())
    }

    pub(super) fn offsets(
        &mut self,
        offset: u64,
        length: u64,
        claim: Result<bool, WireError>,
        mut emit: impl FnMut(Finding),
    ) -> Result<(), TryReserveError> {
        self.lengths.try_reserve(1)?;
        let item = IndexStorageItem::Offsets;
        self.advance(Some(item), &mut emit);
        if self.saw_hint {
            emit(misplaced(item, offset));
        } else {
            self.offsets = Some(Hint::new(offset, claim));
        }
        self.saw_hint = true;
        self.lengths.push(length);
        Ok(())
    }

    pub(super) fn findings(&self) -> [Option<Finding>; 2] {
        [
            self.offsets
                .and_then(|hint| hint.finding(IndexStorageItem::Offsets)),
            self.locator
                .and_then(|hint| hint.finding(IndexStorageItem::Locator)),
        ]
    }

    /// A complete following frame makes both closing hints misplaced,
    /// even while the frame's link is waiting for its witness.
    pub(super) fn findings_before_frame_settles(&self) -> [Option<Finding>; 2] {
        [
            self.offsets
                .map(|hint| misplaced(IndexStorageItem::Offsets, hint.offset)),
            self.locator
                .map(|hint| misplaced(IndexStorageItem::Locator, hint.offset)),
        ]
    }

    fn advance(&mut self, next: Option<IndexStorageItem>, mut emit: impl FnMut(Finding)) {
        let locator = self.locator.take();
        if (next != Some(IndexStorageItem::Locator) || locator.is_some())
            && let Some(offsets) = self.offsets.take()
        {
            emit(misplaced(IndexStorageItem::Offsets, offsets.offset));
        }
        if let Some(locator) = locator {
            emit(misplaced(IndexStorageItem::Locator, locator.offset));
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
        }
    }

    pub(super) fn lengths(&self) -> &[u64] {
        &self.lengths
    }
}

fn misplaced(item: IndexStorageItem, offset: u64) -> Finding {
    Finding {
        item,
        offset,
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
                hints.push(at as u64);
                storage
                    .item(at as u64, item, kind, |finding| observed.push(finding))
                    .unwrap();
            }
            at += item.bytes().len();
        }
        assert_eq!(observed, [] as [Finding; 0]);
        assert_eq!(hints.len(), 2);
        storage
            .frame(at as u64, 1, None, |finding| observed.push(finding))
            .unwrap();
        assert_eq!(
            observed,
            [
                Finding {
                    item: IndexStorageItem::Offsets,
                    offset: hints[0],
                    problem: IndexStorageProblem::Misplaced
                },
                Finding {
                    item: IndexStorageItem::Locator,
                    offset: hints[1],
                    problem: IndexStorageProblem::Misplaced
                },
            ]
        );
    }
}
