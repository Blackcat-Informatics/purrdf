// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::sync::Arc;

use super::{ForwardWork, NO_KEYS, PayloadMode, ReaderClaim, Stream};
use crate::v2::{FrameEnvelope, ReadCapacity, ReadFailure, ReadWork};

impl Stream<'_> {
    /// Start a generation 2 stream that keeps no payload bodies for later
    /// frames. A frame with direct storage has the same verification and
    /// ordered events as in a stream created with [`Self::new`].
    ///
    /// The reader retains verification state and releases payload bytes when
    /// it no longer needs the frame. The term dictionary keeps the text of
    /// each term it reads, so retained memory grows with the terms as well as
    /// with the frames. Use [`Self::new`] for a segment with stored references,
    /// a segment summary, a string index, or a source index of the statement
    /// or adjacency family: their checks compare against the payloads of
    /// earlier frames.
    ///
    /// [`Self::feed`] ends the stream with [`ReadFailure::DirectOnly`] when it
    /// encounters one of those. A refused frame cannot serve as the witness
    /// for a pending link.
    #[must_use]
    pub fn direct_only(limits: ReadCapacity) -> Self {
        let signatures = Arc::default();
        let work = ForwardWork::begin(ReadWork::default(), &signatures, None);
        let mut stream = Self::with_shared_signatures(
            limits,
            signatures,
            &NO_KEYS,
            PayloadMode::DirectOnly,
            work,
        );
        stream.readers = ReaderClaim::SecondOnly;
        stream
    }

    pub(super) fn admit_direct_frame(
        &self,
        frame: Option<&FrameEnvelope<'_>>,
        offset: u64,
    ) -> Result<(), ReadFailure> {
        if let (Some(frame), Some(segment)) = (frame, &self.segment) {
            self.context
                .payload_mode
                .admit_frame(frame, segment.registry, offset)?;
        }
        Ok(())
    }
}
