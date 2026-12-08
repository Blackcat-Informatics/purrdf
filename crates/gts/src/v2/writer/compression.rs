// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Per-frame payload compression for the streaming segment writer.

use core::fmt;

use purrdf_zstd::encoding::{CompressionLevel, CompressionParameters, FrameCompressor};

/// The window the registry's frame header form requires. A payload of at
/// most 64 MiB is a single-segment frame, whose window is the payload itself,
/// so a reader allocates no more than the decoded length it already holds;
/// only a larger payload advertises the 2^26 window (header byte `0x80`).
const WINDOW_LOG: u32 = 26;

/// A zstd compression level for the payloads of a streaming segment writer.
///
/// Compression is a per-frame storage choice and is not part of a segment's
/// canonical form: the same frames compressed at any level, or not at all,
/// read to the same fold. The level is a property of the writer, not of the
/// file, and the output for a given level and payload sequence is
/// byte-deterministic.
///
/// A payload is stored compressed only when it is at least 64 bytes and the
/// frame saves more than 16 bytes. Each compressed payload is one independent
/// zstd frame with the header form the registry requires. Parity frames and
/// empty payloads are always stored plain.
#[derive(Clone, Copy, Debug)]
pub struct FrameCompression {
    parameters: CompressionParameters,
}

impl FrameCompression {
    /// Select a zstd level: `1` is fastest, `22` is smallest and slowest, `0`
    /// selects level 3, and negative levels trade ratio for speed.
    ///
    /// # Errors
    /// Returns [`CompressionLevelError`] if `level` is outside
    /// `-131072..=22`.
    pub fn level(level: i32) -> Result<Self, CompressionLevelError> {
        if !(CompressionLevel::MIN_LEVEL..=CompressionLevel::MAX_LEVEL).contains(&level) {
            return Err(CompressionLevelError { level });
        }
        let parameters = CompressionParameters::builder(CompressionLevel::Level(level))
            .window_log(WINDOW_LOG)
            .build()
            .map_err(|_| CompressionLevelError { level })?;
        Ok(Self { parameters })
    }

    pub(super) fn encoder(self) -> FrameEncoder {
        let mut compressor: FrameCompressor = FrameCompressor::new(self.parameters.level());
        compressor.set_parameters(&self.parameters);
        FrameEncoder {
            compressor,
            scratch: Vec::new(),
        }
    }
}

/// A requested zstd level is outside the supported range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompressionLevelError {
    level: i32,
}

impl CompressionLevelError {
    /// The refused level.
    #[must_use]
    pub const fn requested(&self) -> i32 {
        self.level
    }
}

impl fmt::Display for CompressionLevelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "zstd level {} is outside {}..={}",
            self.level,
            CompressionLevel::MIN_LEVEL,
            CompressionLevel::MAX_LEVEL
        )
    }
}

impl std::error::Error for CompressionLevelError {}

/// One reusable compressor and its output buffer. Every call emits one
/// independent frame, so reuse changes allocation, never bytes.
pub(super) struct FrameEncoder {
    compressor: FrameCompressor,
    scratch: Vec<u8>,
}

impl FrameEncoder {
    /// Compress `payload` into the scratch buffer and hand the buffer out.
    pub(super) fn compress(&mut self, payload: &[u8]) -> Vec<u8> {
        let mut out = core::mem::take(&mut self.scratch);
        self.compressor
            .compress_independent_frame_into(payload, &mut out);
        out
    }

    /// Take back the buffer so the next frame reuses its capacity.
    pub(super) fn recycle(&mut self, scratch: Vec<u8>) {
        self.scratch = scratch;
    }
}

impl fmt::Debug for FrameEncoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FrameEncoder").finish_non_exhaustive()
    }
}
