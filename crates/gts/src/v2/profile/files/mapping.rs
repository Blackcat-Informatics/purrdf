// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Portable PF-files host name mapping and sibling comparisons.

use purrdf_hash::hex;
use purrdf_lex::unicode::{self, TaggedScalar};
use std::collections::TryReserveError;

/// Portable mapping applied to every component of a tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mapping {
    /// Require the exact UTF-8 name on the host.
    Exact,
    /// Encode every stored byte, including bytes of portable names.
    Reversible,
}

/// Portable refusal before any host operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NameError {
    /// The stored component was empty, a dot or two dots.
    Component,
    /// Exact names must be UTF-8.
    Utf8(std::str::Utf8Error),
    /// Mapped name exceeds 255 octets.
    Length {
        /// Bytes supplied to this mapping direction.
        actual: usize,
        /// Maximum input length for this mapping direction.
        limit: usize,
    },
    /// Illegal byte or trailing space or dot.
    Forbidden {
        /// Original component offset.
        offset: usize,
        /// Rejected byte.
        byte: u8,
    },
    /// Reserved device name.
    Device,
    /// The host reserves this name for construction or control.
    Control,
    /// Siblings compare equal under the indicated equivalences.
    Collision(Collisions),
    /// Noncanonical spelling of a reversible component.
    Encoding,
    /// A lowercase digit is not canonical in reversible spelling.
    Lowercase {
        /// Original component offset.
        offset: usize,
        /// Rejected byte.
        byte: u8,
    },
    /// A reversible component has invalid hexadecimal data.
    Hex(hex::HexError),
}

impl purrdf_hash::error::StructuredError for NameError {
    purrdf_hash::error_visit! {
        Component => "gts-files-name-component" {},
        Utf8(cause) => "gts-files-name-utf8" {"cause"=>Cause(cause)},
        Length{actual,limit} => "gts-files-name-length" {"actual"=>ByteCount(*actual as u128),"limit"=>ByteCount(*limit as u128)},
        Forbidden{offset,byte} => "gts-files-name-forbidden" {"offset"=>ByteCount(*offset as u128),"byte"=>Unsigned(u128::from(*byte))},
        Lowercase{offset,byte}=>"gts-files-name-lowercase"{"offset"=>ByteCount(*offset as u128),"byte"=>Unsigned(u128::from(*byte))},
        Hex(cause)=>"gts-files-name-hex"{"cause"=>Cause(cause)},
        Device => "gts-files-name-device" {},
        Control => "gts-files-name-control" {},
        Collision(keys) => "gts-files-name-collision" { "keys" => Record(keys) },
        Encoding => "gts-files-name-encoding" {},
    }
}

impl purrdf_hash::error::StructuredError for Collisions {
    purrdf_hash::error_visit! {
        @tuple self (mask) => "gts-files-collisions" { "mask" => Unsigned(u128::from(*mask)) }
    }
}

/// Sibling comparisons under which distinct names coincide.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Collisions(u8);

/// Portable comparison order for diagnostic reporting.
const KEYS: [&str; 7] = [
    "exact",
    "casefold",
    "nfc",
    "nfc_casefold",
    "nfd",
    "nfd_casefold",
    "windows",
];

impl Collisions {
    /// Names of all comparison rules for this collision.
    pub fn rules(self) -> impl Iterator<Item = &'static str> {
        KEYS.into_iter()
            .enumerate()
            .filter_map(move |(index, key)| (self.0 & (1 << index) != 0).then_some(key))
    }
}

const PREFIX: &str = "gts2~";
const CONTROL: &str = ".gts2-control";

#[test]
fn reversible_and_exact_failures_keep_the_original_offsets_and_input_bounds() {
    use purrdf_hash::error::ErrorValue;
    use purrdf_testkit::error_capture::Capture;
    let mut out = [0; 255];
    let invalid = Mapping::Exact.encode(b"a\xff", &mut out).unwrap_err();
    assert!(matches!(
        Capture::read(&invalid).child("cause").field("valid_up_to"),
        ErrorValue::ByteCount(1)
    ));
    assert_eq!(Mapping::Exact.encode(b"ab", &mut out).unwrap(), "ab");
    let malformed = Mapping::Reversible.decode("gts2~0G", &mut out).unwrap_err();
    let fault = Capture::read(&malformed).child("cause");
    assert!(matches!(fault.field("offset"), ErrorValue::ByteCount(1)));
    assert!(matches!(fault.field("byte"), ErrorValue::Unsigned(71)));
    assert_eq!(
        Mapping::Reversible.decode("gts2~0F", &mut out).unwrap(),
        [15]
    );
    assert_eq!(
        Mapping::Reversible
            .encode(&[1; 125], &mut out)
            .unwrap()
            .len(),
        255
    );
    let error = Mapping::Reversible.encode(&[1; 126], &mut out).unwrap_err();
    let fields = Capture::read(&error);
    assert!(matches!(fields.field("limit"), ErrorValue::ByteCount(125)));
    assert!(matches!(fields.field("actual"), ErrorValue::ByteCount(126)));
}

fn reserved(text: &str) -> bool {
    let stem = text
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches([' ', '.']);
    ["CON", "PRN", "AUX", "NUL"]
        .iter()
        .any(|name| stem.eq_ignore_ascii_case(name))
        || matches!(stem.as_bytes(), [a,b,c,b'1'..=b'9'] if [*a,*b,*c].eq_ignore_ascii_case(b"COM") || [*a,*b,*c].eq_ignore_ascii_case(b"LPT"))
}

impl Mapping {
    /// Map one component without any host normalization. Sibling and
    /// adapter collisions require the complete plan.
    ///
    /// # Errors
    /// Returns the violated portable name constraint.
    pub fn encode<'a>(self, bytes: &[u8], out: &'a mut [u8; 255]) -> Result<&'a str, NameError> {
        if matches!(bytes, b"" | b"." | b"..") {
            return Err(NameError::Component);
        }
        match self {
            Self::Exact => {
                if bytes.len() > out.len() {
                    return Err(NameError::Length {
                        actual: bytes.len(),
                        limit: out.len(),
                    });
                }
                if let Some(offset) = bytes
                    .iter()
                    .position(|b| {
                        matches!(
                            b,
                            0..=31 | b'/' | b'\\' | b'<' | b'>' | b':' | b'"' | b'|' | b'?' | b'*'
                        )
                    })
                    .or_else(|| matches!(bytes.last(), Some(b'.' | b' ')).then(|| bytes.len() - 1))
                {
                    return Err(NameError::Forbidden {
                        offset,
                        byte: bytes[offset],
                    });
                }
                out[..bytes.len()].copy_from_slice(bytes);
                let text = std::str::from_utf8(&out[..bytes.len()]).map_err(NameError::Utf8)?;
                if reserved(text) {
                    return Err(NameError::Device);
                }
                Ok(text)
            }
            Self::Reversible => {
                let limit = (out.len() - PREFIX.len()) / 2;
                if bytes.len() > limit {
                    return Err(NameError::Length {
                        actual: bytes.len(),
                        limit,
                    });
                }
                out[..PREFIX.len()].copy_from_slice(PREFIX.as_bytes());
                hex::encode_upper_to_slice(bytes, &mut out[PREFIX.len()..])
                    .map_err(NameError::Hex)?;
                std::str::from_utf8(&out[..PREFIX.len() + 2 * bytes.len()]).map_err(NameError::Utf8)
            }
        }
    }

    /// Invert one mapped component into the caller's buffer.
    ///
    /// # Errors
    /// Rejects illegal or noncanonical components, including lower-case escapes.
    pub fn decode<'a>(self, name: &str, out: &'a mut [u8; 255]) -> Result<&'a [u8], NameError> {
        if name.len() > out.len() {
            return Err(NameError::Length {
                actual: name.len(),
                limit: out.len(),
            });
        }
        let len = match self {
            Self::Exact => {
                self.encode(name.as_bytes(), out)?;
                name.len()
            }
            Self::Reversible => {
                let digits = name.strip_prefix(PREFIX).ok_or(NameError::Encoding)?;
                if let Some(index) = digits.bytes().position(|b| b.is_ascii_lowercase()) {
                    return Err(NameError::Lowercase {
                        offset: PREFIX.len() + index,
                        byte: digits.as_bytes()[index],
                    });
                }
                let len = hex::decode_to_slice(digits, out).map_err(NameError::Hex)?;
                if matches!(&out[..len], b"" | b"." | b"..") {
                    return Err(NameError::Component);
                }
                len
            }
        };
        Ok(&out[..len])
    }
}

fn fold(name: &str) -> Result<String, TryReserveError> {
    let mut length = 0;
    for c in name.chars() {
        unicode::fold_scalar(c, |part| length += part.len_utf8());
    }
    let mut text = String::new();
    text.try_reserve_exact(length)?;
    for c in name.chars() {
        unicode::fold_scalar(c, |part| text.push(part));
    }
    Ok(text)
}

fn normalized(chars: &[TaggedScalar<()>]) -> Result<String, TryReserveError> {
    let mut out = String::new();
    out.try_reserve_exact(chars.iter().map(|c| c.value.len_utf8()).sum())?;
    out.extend(chars.iter().map(|c| c.value));
    Ok(out)
}

fn keys(name: &str) -> Result<[String; 7], TryReserveError> {
    let mut chars = Vec::new();
    chars.try_reserve_exact(name.chars().count())?;
    chars.extend(name.chars().map(|value| TaggedScalar {
        value,
        metadata: (),
    }));
    let exact = normalized(&chars)?;
    let count = unicode::decomposed_len::<false, _>(&chars)
        .expect("255 UTF-8 bytes have bounded decomposition");
    let mut scratch = Vec::new();
    let mut order = Vec::new();
    scratch.try_reserve_exact(count)?;
    order.try_reserve_exact(count)?;
    unicode::decompose_tagged_preallocated::<false, _>(&mut chars, &mut scratch, &mut order);
    let nfd = normalized(&chars)?;
    scratch.try_reserve_exact(count)?;
    unicode::compose_tagged(&mut chars, &mut scratch, |(), ()| {});
    let nfc = normalized(&chars)?;
    let folded = fold(name)?;
    let folded_nfc = fold(&nfc)?;
    let folded_nfd = fold(&nfd)?;
    let windows = fold(name.trim_end_matches([' ', '.']))?;
    Ok([exact, folded, nfc, folded_nfc, nfd, folded_nfd, windows])
}

/// Compare host controls once and track equivalent siblings per directory.
#[derive(Default)]
pub(super) struct Names {
    controls: [crate::FastSet<String>; 7],
    siblings: [crate::FastSet<(usize, String)>; 7],
}
impl Names {
    pub(super) fn reserve_controls(
        &mut self,
        controls: &[&str],
    ) -> Result<Result<(), NameError>, TryReserveError> {
        for name in std::iter::once(CONTROL).chain(controls.iter().copied()) {
            if name.is_empty() || name.len() > 255 {
                return Ok(Err(NameError::Control));
            }
            for (set, key) in self.controls.iter_mut().zip(keys(name)?) {
                set.try_reserve(1)?;
                set.insert(key);
            }
        }
        Ok(Ok(()))
    }
    pub(super) fn accept(
        &mut self,
        name: &str,
        parent: usize,
    ) -> Result<Result<(), NameError>, TryReserveError> {
        let values = keys(name)?;
        if self
            .controls
            .iter()
            .zip(&values)
            .any(|(set, key)| set.contains(key))
        {
            return Ok(Err(NameError::Control));
        }
        let mut collision = Collisions::default();
        for (index, (set, key)) in self.siblings.iter_mut().zip(values).enumerate() {
            set.try_reserve(1)?;
            if !set.insert((parent, key)) {
                collision.0 |= 1 << index;
            }
        }
        if collision.0 != 0 {
            return Ok(Err(NameError::Collision(collision)));
        }
        Ok(Ok(()))
    }
}
