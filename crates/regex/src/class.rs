// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
//! Set algebra over inclusive scalar intervals. Static property ranges are
//! borrowed. Combining sets materializes only their interval endpoints.

use crate::unicode::{Bmp, CASE_VARIANTS, DIGITS, LETTERS, SPACE, WORD, category, contains};
use std::borrow::Cow;

type Pair = (u32, u32);
const ALL: &[Pair] = &[(0, 0xd7ff), (0xe000, 0x10_ffff)];
static LETTER_BITS: Bmp = Bmp::new(LETTERS);
static WORD_BITS: Bmp = Bmp::new(WORD);
static DIGIT_BITS: Bmp = Bmp::new(DIGITS);

/// A set of Unicode scalars in ascending order.
#[derive(Clone, Default)]
pub struct Class(Cow<'static, [Pair]>, Option<&'static Bmp>);

impl std::fmt::Debug for Class {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Class").field(&self.0).finish()
    }
}

impl Class {
    /// The inclusive, disjoint code point intervals in this class.
    pub fn ranges(&self) -> &[(u32, u32)] {
        &self.0
    }
    /// Test a single Unicode scalar.
    #[inline]
    pub fn contains(&self, c: char) -> bool {
        if (c as u32) < 0x1_0000
            && let Some(bits) = self.1
        {
            return bits.contains(c);
        }
        contains(&self.0, c as u32)
    }

    pub(crate) fn max_width(&self) -> usize {
        self.0
            .last()
            .and_then(|&(_, hi)| char::from_u32(hi))
            .map_or(0, char::len_utf8)
    }
    pub(crate) const fn fixed(ranges: &'static [Pair]) -> Self {
        Self(Cow::Borrowed(ranges), None)
    }
    pub(crate) fn range(lo: char, hi: char) -> Self {
        let (lo, hi) = (lo as u32, hi as u32);
        if lo < 0xd800 && hi >= 0xe000 {
            Self(Cow::Owned(vec![(lo, 0xd7ff), (0xe000, hi)]), None)
        } else {
            Self(Cow::Owned(vec![(lo, hi)]), None)
        }
    }
    pub(crate) fn singleton(&self) -> Option<char> {
        match *self.ranges() {
            [(a, b)] if a == b => char::from_u32(a),
            _ => None,
        }
    }
    pub(crate) fn union(&mut self, other: Self) {
        if self.0.is_empty() {
            *self = other;
        } else {
            self.1 = None;
            self.0.to_mut().extend_from_slice(&other.0);
        }
    }
    pub(crate) fn add(&mut self, lo: char, hi: char) {
        self.1 = None;
        let out = self.0.to_mut();
        if lo < '\u{e000}' && hi >= '\u{e000}' {
            out.extend([(lo as u32, 0xd7ff), (0xe000, hi as u32)]);
        } else {
            out.push((lo as u32, hi as u32));
        }
    }
    pub(crate) fn normalize(&mut self) {
        if let Cow::Owned(ranges) = &mut self.0 {
            ranges.sort_unstable();
            ranges.dedup_by(|next, prev| {
                if next.0 <= prev.1 + 1 {
                    prev.1 = prev.1.max(next.1);
                    true
                } else {
                    false
                }
            });
        }
    }
    pub(crate) fn fold(&mut self, ascii: bool) {
        let mut added = Vec::new();
        for &(lo, hi) in self.ranges() {
            if ascii && lo > 127 {
                break;
            }
            let at = CASE_VARIANTS.partition_point(|&(p, _)| p < lo);
            for &(p, others) in &CASE_VARIANTS[at..] {
                if p > hi || (ascii && p > 127) {
                    break;
                }
                added.extend(
                    others
                        .iter()
                        .copied()
                        .filter(|&v| (!ascii || v <= 127) && !(lo..=hi).contains(&v))
                        .map(|v| (v, v)),
                );
            }
        }
        if !added.is_empty() {
            self.1 = None;
            self.0.to_mut().extend(added);
            self.normalize();
        }
    }
    pub(crate) fn difference(&self, other: &Self) -> Self {
        let mut out = Vec::new();
        let mut at = 0;
        for &(mut lo, hi) in self.ranges() {
            while at < other.0.len() && other.0[at].1 < lo {
                at += 1;
            }
            for &(a, b) in &other.0[at..] {
                if a > hi {
                    break;
                }
                if lo < a {
                    out.push((lo, a - 1));
                }
                lo = b + 1;
                if lo > hi {
                    break;
                }
            }
            if lo <= hi {
                out.push((lo, hi));
            }
        }
        Self(Cow::Owned(out), None)
    }
    pub(crate) fn complement(&self) -> Self {
        Self::fixed(ALL).difference(self)
    }
    pub(crate) fn combine(&self, op: char, right: &Self) -> Self {
        match op {
            '-' => self.difference(right),
            '&' => self.difference(&right.complement()),
            '~' => {
                let mut out = self.difference(right);
                out.union(right.difference(self));
                out.normalize();
                out
            }
            _ => unreachable!("only set operators reach class combination"),
        }
    }
    pub(crate) fn shorthand(key: char, ascii: bool) -> Option<Self> {
        let ranges: &[Pair] = match (key.to_ascii_lowercase(), ascii) {
            ('d', true) => &[(48, 57)],
            ('w', true) => &[(48, 57), (65, 90), (95, 95), (97, 122)],
            ('s', true) => &[(9, 13), (32, 32)],
            ('d', false) => DIGITS,
            ('w', false) => WORD,
            ('s', false) => SPACE,
            _ => return None,
        };
        let bits = match (key, ascii) {
            ('w', false) => Some(&WORD_BITS),
            ('d', false) => Some(&DIGIT_BITS),
            _ => None,
        };
        let set = Self(Cow::Borrowed(ranges), bits);
        Some(if key.is_ascii_uppercase() {
            set.complement()
        } else {
            set
        })
    }
    pub(crate) fn property(name: &str) -> Option<Self> {
        if name.eq_ignore_ascii_case("L") || name.eq_ignore_ascii_case("letter") {
            return Some(Self(Cow::Borrowed(LETTERS), Some(&LETTER_BITS)));
        }
        if name.eq_ignore_ascii_case("Nd") {
            return Some(Self(Cow::Borrowed(DIGITS), Some(&DIGIT_BITS)));
        }
        if name.len() <= 2
            && let Some(ranges) = category(name)
        {
            return Some(Self::fixed(ranges));
        }
        match crate::unicode::resolve_property(name)? {
            "Any" => Some(Self::fixed(ALL)),
            "ASCII" => Some(Self::fixed(&[(0, 127)])),
            "Assigned" => Some(Self::fixed(category("Cn")?).complement()),
            key => category(key)
                .or_else(|| crate::unicode::property(key))
                .map(Self::fixed),
        }
    }

    pub(crate) fn posix(key: &str) -> Option<Self> {
        Some(Self::fixed(match key {
            "alnum" => &[(48, 57), (65, 90), (97, 122)],
            "alpha" => &[(65, 90), (97, 122)],
            "ascii" => &[(0, 127)],
            "blank" => &[(9, 9), (32, 32)],
            "cntrl" => &[(0, 31), (127, 127)],
            "digit" => &[(48, 57)],
            "graph" => &[(33, 126)],
            "lower" => &[(97, 122)],
            "print" => &[(32, 126)],
            "punct" => &[(33, 47), (58, 64), (91, 96), (123, 126)],
            "space" => &[(9, 13), (32, 32)],
            "upper" => &[(65, 90)],
            "word" => &[(48, 57), (65, 90), (95, 95), (97, 122)],
            "xdigit" => &[(48, 57), (65, 70), (97, 102)],
            _ => return None,
        }))
    }
}

pub(crate) fn is_word(c: char) -> bool {
    if c.is_ascii() {
        c.is_ascii_alphanumeric() || c == '_'
    } else {
        if (c as u32) < 0x1_0000 {
            return WORD_BITS.contains(c);
        }
        contains(WORD, c as u32)
    }
}
