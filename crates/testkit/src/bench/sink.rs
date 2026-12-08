// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! A writer that discards its bytes and keeps their count, for benches that
//! measure what a writer emits without measuring a destination.

use std::io::{self, Write};

/// Discards every byte written to it and reports how many were written.
///
/// `write` accepts the whole buffer, so a writer over this sink never sees a
/// short write. `flush` does nothing.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CountingSink {
    bytes: u64,
}

impl CountingSink {
    /// The number of bytes accepted so far.
    #[must_use]
    pub const fn bytes(&self) -> u64 {
        self.bytes
    }
}

impl Write for CountingSink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        // The count is a `u64`, and a slice length fits it on every target.
        self.bytes += buf.len() as u64;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
