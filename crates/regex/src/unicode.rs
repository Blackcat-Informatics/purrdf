// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
//! Unicode 16.0 general categories, XSD blocks and simple folding.
//! The dated XPath profiles have independent character laws.

mod tables;

pub use crate::blocks::unicode_version;

/// XSD block escape names and inclusive code point intervals.
pub const UNICODE_BLOCKS: &[(&str, u32, u32)] = crate::blocks::UNICODE_BLOCKS;

/// Return the inclusive code point interval for a normalized XSD block escape.
pub fn lookup(name: &str) -> Option<(u32, u32)> {
    crate::blocks::lookup(name)
}

/// General categories as ordered, disjoint intervals of Unicode scalar values.
pub const CATEGORIES: &[(&str, &[(u32, u32)])] = tables::CATEGORIES;

/// Simple-fold equivalents of each scalar with at least one other spelling.
pub const CASE_VARIANTS: &[(u32, &[u32])] = tables::CASE_VARIANTS;

// Resolve common scalars directly from the generated tables at compile time.
// The range lists remain the source of truth for set algebra and non-BMP text.
macro_rules! ranges {
    ($table:expr, $key:literal) => {{
        let mut table = $table;
        loop {
            let [(name, spans), rest @ ..] = table else {
                panic!("missing required Unicode property");
            };
            if matches!(name.as_bytes(), $key) {
                break *spans;
            }
            table = rest;
        }
    }};
}

pub(crate) const LETTERS: &[(u32, u32)] = ranges!(CATEGORIES, b"L");
pub(crate) const DIGITS: &[(u32, u32)] = ranges!(CATEGORIES, b"Nd");
pub(crate) const WORD: &[(u32, u32)] = ranges!(tables::PROPERTIES, b"Word");
pub(crate) const ALPHABETIC: &[(u32, u32)] = ranges!(tables::PROPERTIES, b"Alphabetic");
pub(crate) const NUMBERS: &[(u32, u32)] = ranges!(CATEGORIES, b"N");
pub(crate) const SPACE: &[(u32, u32)] = ranges!(tables::PROPERTIES, b"White_Space");

/// A dense bitmap of the basic multilingual plane.
pub(crate) struct Bmp([u64; 1024]);

impl Bmp {
    pub(crate) const fn new(mut ranges: &[(u32, u32)]) -> Self {
        let mut words = [0; 1024];
        while let [(lo, hi), rest @ ..] = ranges {
            let mut i = (*lo >> 6) as usize;
            let last = (*hi >> 6) as usize;
            while i <= last && i < words.len() {
                let left = if i == (*lo >> 6) as usize {
                    u64::MAX << (*lo & 63)
                } else {
                    u64::MAX
                };
                let right = if i == last {
                    u64::MAX >> (63 - (*hi & 63))
                } else {
                    u64::MAX
                };
                words[i] |= left & right;
                i += 1;
            }
            ranges = rest;
        }
        Self(words)
    }

    #[inline]
    pub(crate) fn contains(&self, c: char) -> bool {
        self.0[c as usize >> 6] & 1u64.wrapping_shl(c as u32) != 0
    }
}

pub(crate) fn category(name: &str) -> Option<&'static [(u32, u32)]> {
    if name.eq_ignore_ascii_case("Cs") {
        return Some(&[]);
    }
    CATEGORIES
        .iter()
        .find(|(tag, _)| tag.eq_ignore_ascii_case(name))
        .map(|(_, ranges)| *ranges)
}

pub(crate) fn property(name: &str) -> Option<&'static [(u32, u32)]> {
    let i = tables::PROPERTIES
        .binary_search_by_key(&name, |&(key, _)| key)
        .ok()?;
    Some(tables::PROPERTIES[i].1)
}

fn resolve(name: &str) -> Option<&'static str> {
    let i = tables::ALIASES
        .binary_search_by_key(&name, |&(key, _)| key)
        .ok()?;
    Some(tables::ALIASES[i].1)
}

pub(crate) fn resolve_property(name: &str) -> Option<&'static [(u32, u32)]> {
    // Most callers emit the short, unqualified category spelling.
    if name.len() <= 2
        && let Some(ranges) = category(name)
    {
        return Some(ranges);
    }
    // UAX #44 loose property matching ignores White_Space.
    let key: String = name
        .chars()
        .filter(|&c| !matches!(c, '_' | '-') && !contains(SPACE, c as u32))
        .map(|c| c.to_ascii_lowercase())
        .collect();
    let key = key.strip_prefix("is").unwrap_or(&key);
    let canonical = if let Some((prefix, value)) = key.split_once(['=', ':']) {
        let domain = match prefix {
            "gc" | "generalcategory" => "gc",
            "sc" | "script" => "sc",
            "scx" | "scriptextensions" => "scx",
            "age" => "age",
            "gcb" | "graphemeclusterbreak" => "gcb",
            "wb" | "wordbreak" => "wb",
            "sb" | "sentencebreak" => "sb",
            _ => return None,
        };
        resolve(&format!("{domain}={value}"))?
    } else {
        resolve(key)
            .or_else(|| resolve(&format!("gc={key}")))
            .or_else(|| resolve(&format!("sc={key}")))?
    };
    category(canonical).or_else(|| property(canonical))
}

pub(crate) fn contains(ranges: &[(u32, u32)], point: u32) -> bool {
    let index = ranges.partition_point(|&(_, hi)| hi < point);
    ranges.get(index).is_some_and(|&(lo, _)| lo <= point)
}
