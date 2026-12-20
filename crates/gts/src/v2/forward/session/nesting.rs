// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Caller depth admission for forward item framing.

use purrdf_lex::cbor::{BoundedStructuralFramer, DecodeErrorKind, StructuralError};

use super::{InputItem, Stream, Tail};
use crate::v2::{NESTING_LIMIT, ReadFailure};

/// Only the preceding item's interior can be scanned before the loss.
/// Its first byte is immediately before the scan start.
pub(super) const fn recovery_boundary(refused: u64, failed: u64, start: u64) -> u64 {
    if refused < failed {
        start.saturating_sub(1)
    } else {
        failed
    }
}

impl super::Point {
    pub(super) fn refuse_limit(&mut self, tail: Tail) {
        if let Some(Tail::ReadFailed { offset, .. }) = self.tail {
            self.damage_before_failure = Some(tail);
            self.position = offset;
        } else {
            if let Tail::NestingDepth { offset, .. } = tail {
                self.position = offset + 1;
            }
            self.tail = Some(tail);
            self.damage_before_failure = None;
        }
    }
}

impl Stream<'_> {
    pub(in crate::v2::forward) fn with_nesting_depth(mut self, limit: usize) -> Self {
        self.nesting_depth = limit.min(NESTING_LIMIT);
        self.input = self.new_input(self.origin);
        self
    }

    pub(super) fn new_input(&self, start: u64) -> InputItem {
        InputItem::starting_at(
            start,
            self.limits.payload.stored_bytes_per_frame,
            self.origin,
            self.nesting_depth,
        )
    }

    pub(super) fn take_input(&mut self, start: u64) -> InputItem {
        let next = self.new_input(start);
        core::mem::replace(&mut self.input, next)
    }

    /// End the read at the first item deeper than the nesting bound.
    pub(super) fn stop_at_nesting(
        &mut self,
        error: StructuralError,
        boundary: u64,
        limit: usize,
    ) -> Result<(), ReadFailure> {
        let tail = Self::nesting_tail(error, boundary, limit)?;
        if self.stop.is_none() {
            self.stop = Some(tail);
        }
        Ok(())
    }

    pub(super) fn nesting_tail(
        error: StructuralError,
        boundary: u64,
        limit: usize,
    ) -> Result<Tail, ReadFailure> {
        if limit < NESTING_LIMIT {
            return Err(ReadFailure::ItemDepth {
                limit,
                required: limit + 1,
                cause: error,
            });
        }
        Ok(Tail::NestingDepth {
            offset: error.offset(),
            boundary,
            count: NESTING_LIMIT as u64 + 1,
        })
    }

    /// Recovered items have been delimited under the format or dispatch bound.
    pub(super) fn admit_recovery_depth(&self, bytes: &[u8], start: u64) -> Result<(), ReadFailure> {
        if self.nesting_depth == NESTING_LIMIT {
            return Ok(());
        }
        let mut framer = BoundedStructuralFramer::new(start, self.nesting_depth);
        framer.advance(bytes).map_err(|cause| {
            if matches!(cause.kind(), DecodeErrorKind::Depth { .. }) {
                ReadFailure::ItemDepth {
                    limit: self.nesting_depth,
                    required: self.nesting_depth + 1,
                    cause,
                }
            } else {
                ReadFailure::Framing(cause)
            }
        })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{projected_resync_offsets, rebased_resync};
    use super::*;

    /// Dispatch scans a foreign initial item before applying body depth to
    /// the accepted resynchronization opener at its original file coordinate.
    #[test]
    fn forward_source_dispatch_applies_caller_depth_to_the_recovered_opener() {
        use core::num::NonZeroUsize;

        use purrdf_lex::cbor::head;

        use crate::v2::{BindingSourceRead, ReadLimits, SignatureInputs};

        let opener_offset = 206;
        let opener = rebased_resync(opener_offset as u64);
        let mut file = vec![0x81; 8];
        // The foreign item is eight arrays around one definite byte string.
        // Preserve the embedded opener's declared offset and encoded bytes.
        let length = opener_offset + opener.len() - file.len() - 3;
        head::write_head(&mut file, head::BYTES, length as u64).unwrap();
        assert_eq!(file.len() + length, opener_offset + opener.len());
        file.resize(opener_offset, 0);
        file.extend_from_slice(&opener);
        let mut limits = ReadLimits {
            second_generation_nesting_depth: 3,
            ..ReadLimits::default()
        };
        let audience = b"example";
        let signatures = SignatureInputs::default();
        let whole = BindingSourceRead::read(&file, limits, &signatures, None, audience).unwrap();
        assert_eq!(whole.indexes(audience).count(), 0);
        let forward = |limits, fragment| {
            BindingSourceRead::read_forward(
                &file,
                fragment,
                limits,
                SignatureInputs::default(),
                None,
                audience,
            )
        };
        for fragment in [NonZeroUsize::MIN, NonZeroUsize::new(file.len()).unwrap()] {
            let mut stream = Stream::new(limits.second_generation).with_nesting_depth(3);
            for bytes in file.chunks(fragment.get()) {
                stream.feed(bytes, |_| {}).unwrap();
            }
            assert_eq!(
                projected_resync_offsets(&stream, true),
                [opener_offset as u64]
            );
            let mut short = limits;
            short.second_generation_nesting_depth -= 1;
            assert!(matches!(
                forward(short, fragment),
                Err(ReadFailure::ItemDepth { required: 3, limit: 2, cause })
                    if cause.offset() >= opener_offset as u64
            ));
        }
        limits.second_generation_nesting_depth -= 1;
        let refusal =
            BindingSourceRead::read(&file, limits, &signatures, None, audience).unwrap_err();
        assert!(refusal.offset >= opener_offset);
        assert!(matches!(
            refusal.failure,
            ReadFailure::ItemDepth {
                required: 3,
                limit: 2,
                ..
            }
        ));
    }
}
