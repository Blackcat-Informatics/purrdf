// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use core::cmp::Ordering;
use core::num::NonZeroU64;
use std::collections::TryReserveError;

use purrdf_lex::cbor::head;

use super::{DIGEST_LENGTH, ElidedSignatures, MalformedReason, SIGNATURE_ORDER_PREFIX, WireError};
use crate::v2::fields::{Fields, wire_head_width};
use crate::v2::signature::signature_algorithm;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
struct OrderKey {
    algorithm: u64,
    key_id: [u8; DIGEST_LENGTH],
    value_length: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    List,
    Record,
    Algorithm,
    KeyHead,
    KeyBytes,
    ValueHead,
    ValueBytes,
    Done,
}

/// Check an oversized signature list in wire order. Each value prefix replaces
/// its predecessor after comparison, even when input splits the two values.
#[derive(Debug)]
pub(in crate::v2) struct SignatureShape {
    offset: usize,
    head: [u8; 9],
    head_len: usize,
    head_offset: usize,
    step: Step,
    remaining: u64,
    body: u64,
    record_start: usize,
    current: OrderKey,
    prefix: Vec<u8>,
    value_order: Ordering,
    previous: Option<OrderKey>,
    known_error: Option<WireError>,
    error: Option<WireError>,
}

impl SignatureShape {
    pub(in crate::v2) fn new(offset: usize) -> Self {
        Self {
            offset,
            head: [0; 9],
            head_len: 0,
            head_offset: offset,
            step: Step::List,
            remaining: 0,
            body: 0,
            record_start: offset,
            current: OrderKey::default(),
            prefix: Vec::new(),
            value_order: Ordering::Equal,
            previous: None,
            known_error: None,
            error: None,
        }
    }

    pub(in crate::v2) fn feed(&mut self, mut input: &[u8]) -> Result<(), TryReserveError> {
        while !input.is_empty() && self.error.is_none() {
            if self.body != 0 {
                let length = self.body.min(input.len() as u64) as usize;
                if self.step == Step::KeyBytes {
                    let start = DIGEST_LENGTH - self.body as usize;
                    self.current.key_id[start..start + length].copy_from_slice(&input[..length]);
                } else {
                    self.receive_value(&input[..length])?;
                }
                self.body -= length as u64;
                self.offset = self.offset.saturating_add(length);
                input = &input[length..];
                if self.body == 0 {
                    if self.step == Step::KeyBytes {
                        self.step = Step::ValueHead;
                    } else {
                        self.finish_record();
                    }
                }
                continue;
            }
            if self.head_len == 0 {
                self.head_offset = self.offset;
                self.head[0] = input[0];
                self.head_len = 1;
                self.offset = self.offset.saturating_add(1);
                input = &input[1..];
            }
            let width = wire_head_width(self.head[0]);
            let length = (width - self.head_len).min(input.len());
            self.head[self.head_len..self.head_len + length].copy_from_slice(&input[..length]);
            self.head_len += length;
            self.offset = self.offset.saturating_add(length);
            input = &input[length..];
            if self.head_len == width {
                self.head_len = 0;
                if let Err(cause) = self.check_head(width) {
                    self.error = Some(cause);
                }
            }
        }
        Ok(())
    }

    fn check_head(&mut self, width: usize) -> Result<(), WireError> {
        let offset = self.head_offset;
        offset
            .checked_add(width)
            .ok_or_else(|| WireError::new(MalformedReason::OutOfRange, offset))?;
        let mut fields = Fields::at(&self.head[..width], offset);
        let wrong_length = WireError::new(MalformedReason::WrongLength, offset);
        self.step = match self.step {
            Step::List => {
                self.remaining = fields.array()?;
                if self.remaining == 0 {
                    Step::Done
                } else {
                    Step::Record
                }
            }
            Step::Record => {
                fields.record(3)?;
                self.record_start = offset;
                Step::Algorithm
            }
            Step::Algorithm => {
                let algorithm = fields.uint()?;
                self.current.algorithm = signature_algorithm(algorithm, NonZeroU64::MAX, offset)?;
                if self.known_error.is_none() {
                    self.known_error =
                        signature_algorithm(algorithm, NonZeroU64::MIN, offset).err();
                }
                Step::KeyHead
            }
            Step::KeyHead => {
                self.body = fields.argument(head::BYTES)?;
                if self.body != DIGEST_LENGTH as u64 {
                    return Err(wrong_length);
                }
                Step::KeyBytes
            }
            Step::ValueHead => {
                self.body = fields.argument(head::BYTES)?;
                self.current.value_length = self.body;
                self.value_order = self
                    .previous
                    .map_or(Ordering::Less, |key| key.cmp(&self.current));
                if self.body == 0 {
                    self.finish_record();
                    return Ok(());
                }
                Step::ValueBytes
            }
            _ => return Err(wrong_length),
        };
        Ok(())
    }

    fn receive_value(&mut self, bytes: &[u8]) -> Result<(), TryReserveError> {
        let seen = self.current.value_length - self.body;
        let keep = self.current.value_length.min(SIGNATURE_ORDER_PREFIX as u64);
        if seen >= keep {
            return Ok(());
        }
        let start = seen as usize;
        let end = (keep as usize).min(start.saturating_add(bytes.len()));
        let input = &bytes[..end - start];
        if self.value_order == Ordering::Equal {
            self.value_order = self.prefix[start..end].cmp(input);
        }
        if self.remaining > 1 {
            // Only a record with a successor needs storage. Equal metadata
            // implies equal lengths, so the comparison above can borrow the
            // whole preceding range before these bytes replace it.
            let keep = keep as usize;
            if keep > self.prefix.capacity() {
                let capacity = keep.max((2 * self.prefix.capacity()).min(SIGNATURE_ORDER_PREFIX));
                self.prefix
                    .try_reserve_exact(capacity - self.prefix.len())?;
            }
            if keep > self.prefix.len() {
                self.prefix.resize(keep, 0);
            }
            self.prefix[start..end].copy_from_slice(input);
        }
        Ok(())
    }

    fn finish_record(&mut self) {
        if self.value_order != Ordering::Less {
            self.error = Some(WireError::new(
                MalformedReason::UnorderedOrRepeated,
                self.record_start,
            ));
            return;
        }
        self.previous = Some(self.current);
        self.remaining -= 1;
        self.step = if self.remaining == 0 {
            Step::Done
        } else {
            Step::Record
        };
    }

    pub(in crate::v2) fn finish(self, omitted: usize) -> ElidedSignatures {
        let later_registry = self.error.map_or_else(
            || {
                if self.step == Step::Done {
                    Ok(())
                } else {
                    let at = if self.head_len != 0 || self.body != 0 {
                        self.head_offset
                    } else {
                        self.offset
                    };
                    Err(WireError::new(MalformedReason::WrongLength, at))
                }
            },
            Err,
        );
        ElidedSignatures {
            omitted,
            known_registry: self.known_error.map_or(later_registry, Err),
            later_registry,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_head_outside_the_host_offset_range_is_refused() {
        let mut last = SignatureShape::new(usize::MAX - 1);
        last.feed(&[0x80]).unwrap();
        assert_eq!(last.finish(1).known_registry, Ok(()));

        let mut outside = SignatureShape::new(usize::MAX);
        outside.feed(&[0x80]).unwrap();
        assert_eq!(
            outside.finish(1).known_registry,
            Err(WireError::new(MalformedReason::OutOfRange, usize::MAX))
        );
    }
}
