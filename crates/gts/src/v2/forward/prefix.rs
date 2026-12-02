// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::collections::TryReserveError;

/// The first bytes of an item that are available to test a resync candidate.
#[derive(Debug)]
pub(super) struct KeptPrefix {
    start: u64,
    through: u64,
    cap: u64,
    bytes: Vec<u8>,
}

impl KeptPrefix {
    pub(super) const fn new(start: u64, cap: u64) -> Self {
        Self {
            start,
            through: start,
            cap,
            bytes: Vec::new(),
        }
    }

    pub(super) fn append(&mut self, bytes: &[u8]) -> Result<(), TryReserveError> {
        let retain = self
            .cap
            .saturating_sub(self.bytes.len() as u64)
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
        (self.through - self.start == self.bytes.len() as u64).then_some(&self.bytes)
    }

    pub(super) fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub(super) fn into_bytes(self) -> Vec<u8> {
        debug_assert!(self.whole().is_some());
        self.bytes
    }

    pub(super) fn reset(&mut self, start: u64) {
        self.start = start;
        self.through = start;
        self.bytes.clear();
    }
}
