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
    /// Byte offset of the frame's first byte, with the same origin as
    /// [`SegmentWriter::position`](crate::v2::SegmentWriter::position): the
    /// segment's first byte for a new writer, even on a sink that already
    /// holds data, and the start of the file for an appended writer.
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
    /// Encoded length of the most recent pack frame, which parity frames and
    /// cadence commits written after it in the same append do not change.
    last_pack_length: u64,
}

impl Positions {
    pub(super) const fn new(offset: u64) -> Self {
        Self {
            offset,
            recorded: None,
            last_pack_length: 0,
        }
    }

    pub(super) const fn offset(&self) -> u64 {
        self.offset
    }

    /// Encoded length of the most recent pack frame noted, or zero before one.
    pub(super) const fn last_pack_length(&self) -> u64 {
        self.last_pack_length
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
    ///
    /// # Errors
    /// Returns an error if the position would exceed the wire length.
    pub(super) fn note(&mut self, frame_type: FrameType, length: u64) -> io::Result<()> {
        let end = self.offset.checked_add(length).ok_or_else(overflow)?;
        if frame_type == FrameType::Pack {
            self.last_pack_length = length;
        }
        if let Some(recorded) = &mut self.recorded {
            // `reserve` ran before the frame was written.
            recorded.push(FramePosition {
                offset: self.offset,
                length,
                frame_type,
            });
        }
        self.offset = end;
        Ok(())
    }

    /// Move every position by `shift` bytes, for frames staged in a scratch
    /// buffer that was then written at an absolute file position.
    pub(super) fn rebase(&mut self, shift: u64) -> io::Result<()> {
        self.offset = self.offset.checked_add(shift).ok_or_else(overflow)?;
        for frame in self.recorded.iter_mut().flatten() {
            frame.offset = frame.offset.checked_add(shift).ok_or_else(overflow)?;
        }
        Ok(())
    }

    pub(super) fn take(&mut self) -> Option<Vec<FramePosition>> {
        self.recorded.as_mut().map(core::mem::take)
    }
}

fn overflow() -> io::Error {
    io::Error::other("GTS frame position exceeds the wire length")
}
