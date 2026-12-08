// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The byte positions of the frames a streaming segment writer appends.

use std::io;

use crate::v2::FrameType;

/// Where one frame lies in the bytes a segment writer wrote.
///
/// The extent covers the whole encoded frame item. It is the offset and length
/// a whole read of the finished segment reports for the same frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct FramePosition {
    /// Byte offset of the frame's first byte, counted from the writer's first
    /// byte.
    pub offset: u64,
    /// Encoded length of the frame in bytes.
    pub length: u64,
    /// The type of the frame.
    pub frame_type: FrameType,
}

#[derive(Debug)]
pub(super) struct Positions {
    offset: u64,
    recorded: Option<Vec<FramePosition>>,
}

impl Positions {
    pub(super) const fn new(offset: u64) -> Self {
        Self {
            offset,
            recorded: None,
        }
    }

    pub(super) const fn offset(&self) -> u64 {
        self.offset
    }

    pub(super) fn enable(&mut self) {
        self.recorded.get_or_insert_with(Vec::new);
    }

    /// Make room for one more position so that [`Self::note`] cannot fail
    /// after its frame has been written.
    pub(super) fn reserve(&mut self) -> io::Result<()> {
        if let Some(recorded) = &mut self.recorded {
            recorded.try_reserve(1).map_err(io::Error::other)?;
        }
        Ok(())
    }

    /// Account for a frame of `length` bytes that has just been written.
    pub(super) fn note(&mut self, frame_type: FrameType, length: u64) {
        if let Some(recorded) = &mut self.recorded {
            // `reserve` ran before the frame was written.
            recorded.push(FramePosition {
                offset: self.offset,
                length,
                frame_type,
            });
        }
        self.offset = self.offset.saturating_add(length);
    }

    pub(super) fn take(&mut self) -> Option<Vec<FramePosition>> {
        self.recorded.as_mut().map(core::mem::take)
    }
}
