// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Writer-recorded positions of transparent slots under the original
//! opener. State frames never enter the ordinary range or parity input.

use super::{
    Digest, FramePosition, FrameType, Range, positions::Positions, snapshot_commit, write_frame,
};
use crate::v2::snapshot::transport::HEADER;
use std::io::{self, Write as _};

pub(in crate::v2) struct Segment<'a> {
    positions: Positions,
    bytes: io::Cursor<&'a mut [u8]>,
    opener: Digest,
}

impl<'a> Segment<'a> {
    pub(in crate::v2) fn new(
        output: &'a mut [u8],
        prefix: &[u8],
        opener: Digest,
    ) -> io::Result<Self> {
        let mut bytes = io::Cursor::new(output);
        bytes.write_all(prefix)?;
        bytes.write_all(&HEADER)?;
        let mut positions = Positions::new(bytes.position());
        positions.enable();
        Ok(Self {
            positions,
            bytes,
            opener,
        })
    }

    pub(in crate::v2) fn push(&mut self, content: &[u8], payload: &[u8]) -> io::Result<Digest> {
        self.positions.reserve()?;
        let start = self.bytes.position();
        let id = write_frame(
            &mut self.bytes,
            &self.opener,
            FrameType::StatePage,
            payload,
            |out| out.write_all(content),
        )?;
        self.positions
            .note(FrameType::StatePage, self.bytes.position() - start)?;
        Ok(id)
    }

    pub(in crate::v2) fn finish(mut self) -> io::Result<(usize, Vec<FramePosition>)> {
        let start = self.bytes.position();
        self.positions.reserve()?;
        snapshot_commit(&mut self.bytes, &self.opener, &Range::new(&self.opener))?;
        self.positions
            .note(FrameType::Commit, self.bytes.position() - start)?;
        let positions = self.positions.take().ok_or(io::ErrorKind::InvalidData)?;
        // The cursor only advances by writing to a fixed slice.
        Ok((self.bytes.position() as usize, positions))
    }
}
