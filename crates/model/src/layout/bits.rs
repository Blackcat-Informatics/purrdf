// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Bit-exact loads and masked stores.
//!
//! Image bit `b` is bit `b % 8` of byte `b / 8`, counting from the least
//! significant bit. A little-endian value of width `w` at bit `o` keeps its
//! bit `k` in image bit `o + k`, so a byte-aligned little-endian integer has
//! its ordinary byte order. A big-endian value is byte-aligned and stores its
//! most significant byte first.

/// The bytes a span of `width` bits at bit `offset` touches, and the shift of
/// its first bit inside the first byte. `None` when the span leaves `len`.
fn window(len: usize, offset: u64, width: u32) -> Option<(usize, usize, u32)> {
    let first = usize::try_from(offset / 8).ok()?;
    let shift = (offset % 8) as u32;
    let touched = (shift + width).div_ceil(8) as usize;
    let end = first.checked_add(touched)?;
    (end <= len).then_some((first, end, shift))
}

const fn low_mask(width: u32) -> u128 {
    (1_u128 << width) - 1
}

/// Load an unsigned little-endian value of 1 to 64 bits.
pub(super) fn load(bytes: &[u8], offset: u64, width: u32) -> Option<u64> {
    let (first, end, shift) = window(bytes.len(), offset, width)?;
    if shift == 0 && width % 8 == 0 {
        let mut word = [0_u8; 8];
        word.get_mut(..end - first)?
            .copy_from_slice(bytes.get(first..end)?);
        return Some(u64::from_le_bytes(word));
    }
    let mut word = 0_u128;
    for (position, byte) in bytes.get(first..end)?.iter().enumerate() {
        word |= u128::from(*byte) << (8 * position);
    }
    // The mask keeps `width <= 64` bits, so the narrowing is exact.
    #[allow(clippy::cast_possible_truncation, reason = "masked to at most 64 bits")]
    Some(((word >> shift) & low_mask(width)) as u64)
}

/// Store the low `width` bits of `value` little-endian. Every other bit of
/// the touched bytes keeps its value.
pub(super) fn store(bytes: &mut [u8], offset: u64, width: u32, value: u64) -> Option<()> {
    let (first, end, shift) = window(bytes.len(), offset, width)?;
    if shift == 0 && width % 8 == 0 {
        bytes
            .get_mut(first..end)?
            .copy_from_slice(value.to_le_bytes().get(..end - first)?);
        return Some(());
    }
    let mask = low_mask(width) << shift;
    let bits = (u128::from(value) << shift) & mask;
    for (position, byte) in bytes.get_mut(first..end)?.iter_mut().enumerate() {
        let lane = 8 * position;
        #[allow(clippy::cast_possible_truncation, reason = "one byte lane")]
        let (keep, set) = ((mask >> lane) as u8, (bits >> lane) as u8);
        *byte = (*byte & !keep) | set;
    }
    Some(())
}

/// Reverse the low `width / 8` bytes of `value`. `width` is a whole number of
/// bytes from 8 to 64.
const fn swap(value: u64, width: u32) -> u64 {
    value.swap_bytes() >> (64 - width)
}

/// Load a value in the stated byte order.
pub(super) fn load_ordered(bytes: &[u8], offset: u64, width: u32, big: bool) -> Option<u64> {
    let value = load(bytes, offset, width)?;
    Some(if big { swap(value, width) } else { value })
}

/// Store a value in the stated byte order.
pub(super) fn store_ordered(
    bytes: &mut [u8],
    offset: u64,
    width: u32,
    big: bool,
    value: u64,
) -> Option<()> {
    store(
        bytes,
        offset,
        width,
        if big { swap(value, width) } else { value },
    )
}

/// The byte range of a byte-aligned span.
pub(super) fn byte_range(offset: u64, bytes: u32) -> Option<core::ops::Range<usize>> {
    let start = usize::try_from(offset / 8).ok()?;
    Some(start..start.checked_add(bytes as usize)?)
}

/// The first set bit in `[start, end)`, if any.
pub(super) fn first_set(bytes: &[u8], start: u64, end: u64) -> Option<u64> {
    let mut bit = start;
    while bit < end {
        let byte = usize::try_from(bit / 8).ok()?;
        let shift = bit % 8;
        let span = (8 - shift).min(end - bit);
        #[allow(clippy::cast_possible_truncation, reason = "span is at most 8")]
        let mask = ((1_u16 << span) - 1) as u8;
        let set = (bytes.get(byte)? >> shift) & mask;
        if set != 0 {
            return Some(bit + u64::from(set.trailing_zeros()));
        }
        bit += span;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A masked store changes exactly the bits of its span, on every offset
    /// inside a byte and at every width, and loads back what it stored.
    #[test]
    fn a_store_changes_only_its_span_and_loads_back() {
        let pattern: [u8; 12] = [
            0xa5, 0x3c, 0xff, 0x00, 0x96, 0x69, 0x5a, 0xc3, 0x0f, 0xf0, 0x81, 0x7e,
        ];
        for width in 1..=64_u32 {
            for offset in 0..=(96 - u64::from(width)) {
                let mut bytes = pattern;
                let value = 0x9e37_79b9_7f4a_7c15_u64 & (u64::MAX >> (64 - width));
                store(&mut bytes, offset, width, value).expect("in range");
                assert_eq!(load(&bytes, offset, width), Some(value));
                for bit in 0..96_u64 {
                    if bit < offset || bit >= offset + u64::from(width) {
                        let index = (bit / 8) as usize;
                        let mask = 1 << (bit % 8);
                        assert_eq!(bytes[index] & mask, pattern[index] & mask, "bit {bit}");
                    }
                }
            }
        }
    }

    /// A span that leaves the buffer is refused, and its neighbour that ends
    /// exactly at the end is admitted.
    #[test]
    fn a_span_past_the_end_is_refused() {
        let mut bytes = [0_u8; 2];
        assert_eq!(store(&mut bytes, 9, 8, 1), None);
        assert_eq!(store(&mut bytes, 8, 8, 0xff), Some(()));
        assert_eq!(bytes, [0, 0xff]);
    }

    /// Big-endian storage puts the most significant byte first.
    #[test]
    fn big_endian_reverses_the_bytes() {
        let mut bytes = [0_u8; 4];
        store_ordered(&mut bytes, 0, 32, true, 0x0102_0304).expect("in range");
        assert_eq!(bytes, [1, 2, 3, 4]);
        assert_eq!(load_ordered(&bytes, 0, 32, true), Some(0x0102_0304));
    }
}
