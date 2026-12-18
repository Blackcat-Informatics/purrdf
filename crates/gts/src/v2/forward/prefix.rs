// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::collections::TryReserveError;

/// The first bytes of an item that are available to test a resync candidate.
///
/// The retained bytes are `bytes[head..]`. A prefix that takes over a buffer
/// whose front it no longer needs keeps that front until it is at least as
/// long as the retained bytes, so dropping it moves each byte at most once.
#[derive(Debug)]
pub(super) struct KeptPrefix {
    start: u64,
    through: u64,
    cap: u64,
    head: usize,
    bytes: Vec<u8>,
}

impl KeptPrefix {
    pub(super) const fn new(start: u64, cap: u64) -> Self {
        Self {
            start,
            through: start,
            cap,
            head: 0,
            bytes: Vec::new(),
        }
    }

    /// Keep `bytes[head..]`, which holds the input from `start`, without
    /// copying it.
    pub(super) fn adopt(start: u64, cap: u64, bytes: Vec<u8>, head: usize) -> Self {
        debug_assert!(head <= bytes.len() && (bytes.len() - head) as u64 <= cap);
        Self {
            start,
            through: start + (bytes.len() - head) as u64,
            cap,
            head,
            bytes,
        }
    }

    fn kept(&self) -> &[u8] {
        &self.bytes[self.head..]
    }

    pub(super) fn append(&mut self, bytes: &[u8]) -> Result<(), TryReserveError> {
        if self.head != 0 && self.head >= self.bytes.len() - self.head {
            self.bytes.drain(..self.head);
            self.head = 0;
        }
        let retain = self
            .cap
            .saturating_sub(self.kept().len() as u64)
            .min(bytes.len() as u64);
        let retain = retain as usize;
        self.bytes.try_reserve(retain)?;
        self.bytes.extend_from_slice(&bytes[..retain]);
        // The input walk checked that these absolute offsets fit u64.
        self.through += bytes.len() as u64;
        Ok(())
    }

    pub(super) const fn start(&self) -> u64 {
        self.start
    }

    pub(super) const fn end(&self) -> u64 {
        self.through
    }

    pub(super) fn whole(&self) -> Option<&[u8]> {
        let kept = self.kept();
        (self.through - self.start == kept.len() as u64).then_some(kept)
    }

    pub(super) fn bytes(&self) -> &[u8] {
        self.kept()
    }

    pub(super) const fn cap(&self) -> u64 {
        self.cap
    }

    pub(super) fn into_bytes(mut self) -> Vec<u8> {
        debug_assert!(self.whole().is_some());
        self.bytes.drain(..self.head);
        self.bytes
    }

    /// The buffer and the offset of the first retained byte in it, for a
    /// replay that reads from there.
    pub(super) fn into_replay(self) -> (Vec<u8>, usize) {
        debug_assert!(self.whole().is_some());
        (self.bytes, self.head)
    }

    pub(super) fn reset(&mut self, start: u64) {
        self.start = start;
        self.through = start;
        self.head = 0;
        self.bytes.clear();
    }
}
