// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Structure and original string bytes without text admission.

use super::super::{Value, head};
use super::{
    BorrowedItem, ByteChunks, DecodeError, Limits, OwnedOutput, Slice, SpanOutput, decode_item_to,
};

/// A source-backed item with checked container and string extents.
///
/// Unlike [`BorrowedItem`], this view does not assert that text is UTF-8.
/// Use it when a format distinguishes malformed text from byte strings.
#[derive(Clone, Copy, Debug)]
pub struct StructuralItem<'a>(BorrowedItem<'a>);

impl<'a> From<BorrowedItem<'a>> for StructuralItem<'a> {
    fn from(item: BorrowedItem<'a>) -> Self {
        Self(item)
    }
}

/// Frame the first item without validating the contents of its text strings.
///
/// # Errors
/// Returns a structural grammar, extent or depth failure.
pub fn structural_prefix(
    bytes: &[u8],
    limits: Limits,
) -> Result<(StructuralItem<'_>, usize), DecodeError> {
    let mut source = Slice { bytes, pos: 0 };
    decode_item_to(
        &mut source,
        limits,
        false,
        &mut SpanOutput::<_, true> {
            depth: 0,
            visit: &mut |_| {},
        },
    )?;
    Ok((
        StructuralItem(BorrowedItem {
            encoded: &bytes[..source.pos],
            limits,
        }),
        source.pos,
    ))
}

impl<'a> StructuralItem<'a> {
    pub(crate) const fn borrowed(self) -> BorrowedItem<'a> {
        self.0
    }

    /// Frame exactly one item without validating text bytes.
    ///
    /// # Errors
    /// Returns structural grammar, extent, depth or trailing-data failures.
    pub fn parse(bytes: &'a [u8], limits: Limits) -> Result<Self, DecodeError> {
        let (item, used) = structural_prefix(bytes, limits)?;
        if used != bytes.len() {
            return Err(DecodeError::new(super::DecodeErrorKind::Trailing, used));
        }
        Ok(item)
    }

    /// Exact extent, including the original width and container framing.
    #[must_use]
    pub const fn encoded(self) -> &'a [u8] {
        self.0.encoded()
    }

    /// The encoded major type, before any interpretation.
    #[must_use]
    pub fn major(self) -> u8 {
        self.0.major()
    }

    /// Raw text chunks with the original boundaries, even if invalid UTF-8.
    pub fn text_chunks(self) -> Option<ByteChunks<'a>> {
        self.0.string_chunks(head::TEXT)
    }

    /// Original byte-string chunks. A text string is not a byte string.
    pub fn byte_chunks(self) -> Option<ByteChunks<'a>> {
        self.0.byte_chunks()
    }

    /// Ordered children of an array.
    pub fn array(self) -> Option<impl Iterator<Item = Result<Self, DecodeError>> + use<'a>> {
        self.0
            .array()
            .map(|children| children.map(|child| child.map(Self)))
    }

    /// Ordered entries of a map, including any duplicate keys.
    pub fn map(self) -> Option<impl Iterator<Item = Result<(Self, Self), DecodeError>> + use<'a>> {
        self.0
            .map()
            .map(|entries| entries.map(|entry| entry.map(|(key, value)| (Self(key), Self(value)))))
    }

    /// The first text key matching the given name byte for byte.
    ///
    /// # Errors
    /// Returns a resource failure when navigating the entries.
    pub fn get(self, name: &str) -> Result<Option<Self>, DecodeError> {
        let Some(entries) = self.map() else {
            return Ok(None);
        };
        for entry in entries {
            let (key, value) = entry?;
            if key
                .text_chunks()
                .is_some_and(|chunks| chunks.flatten().copied().eq(name.bytes()))
            {
                return Ok(Some(value));
            }
        }
        Ok(None)
    }

    /// The original tag and its child, without interpreting bignum tags.
    pub fn tag(self) -> Option<(u64, Self)> {
        self.0.tag().map(|(tag, child)| (tag, Self(child)))
    }

    /// Project a value through the ordinary decoder, including its text checks.
    ///
    /// # Errors
    /// Returns failures of ordinary CBOR admission.
    pub fn decode(self) -> Result<Value, DecodeError> {
        self.0.decode()
    }

    /// Decode the whole value, widening every float by bits at any nesting
    /// depth. Text is still admitted as UTF-8.
    ///
    /// # Errors
    /// Returns a text, extent, or resource refusal from the shared decoder.
    pub fn decode_bitwise(self) -> Result<Value, DecodeError> {
        let mut source = Slice {
            bytes: self.encoded(),
            pos: 0,
        };
        decode_item_to(&mut source, self.0.limits, false, &mut OwnedOutput::<true>)
            .map_err(Into::into)
    }

    /// The float as a 32-bit float if every bit survives conversion.
    pub fn exact_float32(self) -> Option<f32> {
        super::super::encode::exact_float32(f64::from_bits(self.float_bits()?))
    }

    /// The float widened to 64 bits, preserving the sign and payload of every NaN.
    pub fn float_bits(self) -> Option<u64> {
        let mut encoded = self.encoded();
        let initial = *encoded.first()?;
        if !matches!(initial, 0xf9..=0xfb) {
            return None;
        }
        let bits = head::read_argument(&mut encoded, 7)?;
        Some(match initial {
            0xf9 => super::f16_to_f64(bits as u16).to_bits(),
            0xfa => super::f32_to_f64_bits(bits as u32),
            _ => bits,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cbor::{DecodeErrorKind, borrowed_prefix};

    #[test]
    fn structural_text_bytes_do_not_relax_ordinary_text_admission() {
        let bytes = [0x82, 0x7f, 0x61, b'a', 0x61, 0xff, 0xff, 0x41, 0xff, 0xf6];
        let (item, used) = structural_prefix(&bytes, Limits::DEFAULT).unwrap();
        assert_eq!(used, bytes.len() - 1);
        let mut children = item.array().unwrap();
        let text = children.next().unwrap().unwrap();
        assert_eq!(
            text.text_chunks().unwrap().collect::<Vec<_>>(),
            [b"a", b"\xff"]
        );
        assert!(text.byte_chunks().is_none());
        let byte_string = children.next().unwrap().unwrap();
        assert!(byte_string.text_chunks().is_none());
        assert_eq!(
            byte_string.byte_chunks().unwrap().contiguous(),
            Some(&b"\xff"[..])
        );
        assert_eq!(
            borrowed_prefix(&bytes, Limits::DEFAULT).unwrap_err().kind(),
            DecodeErrorKind::InvalidUtf8
        );

        let mut valid = bytes;
        valid[5] = b'b';
        assert!(borrowed_prefix(&valid, Limits::DEFAULT).is_ok());
        assert_eq!(
            structural_prefix(&bytes[..7], Limits::DEFAULT)
                .unwrap_err()
                .kind(),
            DecodeErrorKind::Truncated
        );
    }

    #[test]
    fn conversion_float_bits_keep_signaling_nan_payload_and_negative_zero() {
        let bits = |bytes| {
            structural_prefix(bytes, Limits::DEFAULT)
                .unwrap()
                .0
                .float_bits()
        };
        assert_eq!(bits(&[0xf9, 0xfe, 0x01]), Some(0xfff8_0400_0000_0000));
        assert_eq!(
            bits(&[0xfa, 0xff, 0x80, 0x00, 0x01]),
            Some(0xfff0_0000_2000_0000)
        );
        assert_eq!(
            bits(&[0xfa, 0x80, 0x00, 0x00, 0x00]),
            Some(0x8000_0000_0000_0000)
        );
        let mixed = [0x81, 0xa1, 0x61, b'x', 0xfa, 0xff, 0x80, 0x00, 0x01];
        let item = StructuralItem::parse(&mixed, Limits::DEFAULT).unwrap();
        let decoded = item.decode_bitwise().unwrap();
        let Value::Array(items) = &decoded else {
            panic!("array of metadata values");
        };
        let Value::Map(entries) = &items[0] else {
            panic!("metadata map");
        };
        let Value::Float(float) = entries[0].1 else {
            panic!("single-precision float");
        };
        assert_eq!(float.to_bits(), 0xfff0_0000_2000_0000);
        let mut key = Vec::new();
        crate::cbor::write_canonical_wide(&items[0], &mut key).unwrap();
        assert_eq!(
            key,
            [
                0xa1, 0x61, b'x', 0xfb, 0xff, 0xf0, 0x00, 0x00, 0x20, 0, 0, 0
            ]
        );
    }

    #[test]
    fn conversion_identity_canonicalizes_specials_in_both_item_wide_forms() {
        let source = [
            0xa2, 0x63, b'n', b'a', b'n', 0xf9, 0xfe, 0x01, 0x66, b'f', b'i', b'n', b'i', b't',
            b'e', 0xfa, 0x3f, 0xc0, 0x00, 0x00,
        ];
        let item = StructuralItem::parse(&source, Limits::DEFAULT).unwrap();
        let mut shortest = Vec::new();
        crate::cbor::write_canonical_structural_map(item, &[], &mut shortest).unwrap();
        assert_eq!(
            shortest,
            [
                0xa2, 0x63, b'n', b'a', b'n', 0xf9, 0x7e, 0x00, 0x66, b'f', b'i', b'n', b'i', b't',
                b'e', 0xf9, 0x3e, 0x00,
            ]
        );

        let mut wide = Vec::new();
        crate::cbor::write_canonical_structural_map_wide(item, &[], &mut wide).unwrap();
        assert_eq!(
            wide,
            [
                0xa2, 0x63, b'n', b'a', b'n', 0xf9, 0x7e, 0x00, 0x66, b'f', b'i', b'n', b'i', b't',
                b'e', 0xfb, 0x3f, 0xf8, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            ]
        );
    }
}
