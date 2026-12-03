// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use crate::v2::fields::{Fields, wire_head_width};
use crate::v2::{MalformedReason, WireError};

#[derive(Clone, Copy, Debug)]
pub(super) struct ProfileLength {
    pub(super) length: u64,
    pub(super) missing_spans: u64,
}

/// Borrow the existing keyed item length list without allocating a projection.
#[derive(Clone, Copy, Debug)]
pub(super) enum LengthView<'a> {
    Plain(&'a [u64]),
    Stream(&'a [ProfileLength]),
}

impl LengthView<'_> {
    pub(super) const fn len(self) -> usize {
        match self {
            Self::Plain(lengths) => lengths.len(),
            Self::Stream(lengths) => lengths.len(),
        }
    }

    fn get(self, index: usize) -> Option<u64> {
        match self {
            Self::Plain(lengths) => lengths.get(index).copied(),
            Self::Stream(lengths) => lengths.get(index).map(|entry| entry.length),
        }
    }

    pub(super) fn iter(self) -> impl ExactSizeIterator<Item = u64> {
        (0..self.len()).map(move |index| self.get(index).expect("index is in the length list"))
    }

    pub(super) fn missing_spans(self, index: usize) -> u64 {
        match self {
            Self::Plain(_) => 0,
            Self::Stream(lengths) => lengths.get(index).map_or(0, |entry| entry.missing_spans),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Lengths<'a> {
    pub(super) settled: LengthView<'a>,
    pub(super) held: [Option<u64>; 2],
}

impl Lengths<'_> {
    fn count(self) -> u64 {
        self.settled.len() as u64 + self.held.iter().flatten().count() as u64
    }

    fn length(self, index: u64) -> Option<u64> {
        let index = usize::try_from(index).ok()?;
        if index < self.settled.len() {
            return self.settled.get(index);
        }
        self.held
            .into_iter()
            .flatten()
            .nth(index - self.settled.len())
    }
}

/// Compare an offsets list as its integer heads arrive. Retain no list bytes.
#[derive(Debug)]
pub(super) struct OffsetClaim {
    next: Option<(u64, u64)>,
    matches: bool,
    at: u64,
    head: [u8; 9],
    filled: usize,
}

impl OffsetClaim {
    pub(super) const fn new(at: usize) -> Self {
        Self {
            next: None,
            matches: true,
            at: at as u64,
            head: [0; 9],
            filled: 0,
        }
    }

    pub(super) fn feed(&mut self, mut bytes: &[u8], lengths: Lengths<'_>) -> Result<(), WireError> {
        while let Some(&first) = bytes.first() {
            if self.filled == 0 {
                self.head[0] = first;
            }
            let width = wire_head_width(self.head[0]);
            let taken = bytes.len().min(width - self.filled);
            let (head, rest) = bytes.split_at(taken);
            self.head[self.filled..self.filled + taken].copy_from_slice(head);
            self.filled += taken;
            bytes = rest;
            if self.filled == width {
                self.compare_head(width, lengths)?;
                self.at += width as u64;
                self.filled = 0;
            }
        }
        Ok(())
    }

    fn compare_head(&mut self, width: usize, lengths: Lengths<'_>) -> Result<(), WireError> {
        let at = self.at;
        let at = usize::try_from(at)
            .unwrap_or(usize::MAX)
            .min(usize::MAX - width);
        let mut field = Fields::at(&self.head[..width], at);
        if let Some((count, checked)) = self.next {
            if checked == count {
                return Err(WireError::new(MalformedReason::WrongLength, at));
            }
            self.matches &= lengths.length(checked) == Some(field.uint()?);
            self.next = Some((count, checked + 1));
        } else {
            let count = field.array()?;
            self.matches = count == lengths.count();
            self.next = Some((count, 0));
        }
        Ok(())
    }

    pub(super) fn finish(&self) -> Result<bool, WireError> {
        if self.filled == 0 && self.next.is_some_and(|(count, checked)| count == checked) {
            Ok(self.matches)
        } else {
            Err(WireError::new(
                MalformedReason::WrongLength,
                usize::try_from(self.at).unwrap_or(usize::MAX),
            ))
        }
    }
}
