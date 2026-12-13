// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The character classes that bound Org tags, drawer names and priorities.
//!
//! Tags: Org reads a tag as `[[:alnum:]_@#%]+`. Emacs defines `[:alnum:]` as
//! the general categories Letter, Mark, `Nd` and `Nl`; the categories come from
//! the Unicode 16.0 tables of `purrdf_regex::unicode`. A superscript or
//! enclosed digit (`No`) is not a tag character and a combining mark is.
//!
//! Drawers: `org-drawer-regexp` reads a name as `\(?:\w\|[-_]\)+`, where `\w`
//! is the word syntax of the Org mode syntax table. Emacs derives that syntax
//! from its own character tables, not from one Unicode property, so
//! [`DRAWER`] enumerates it: every code point that matches the regular
//! expression `\`\(?:\w\|[-_]\)\'` in an Org mode buffer, collected over all
//! scalar values with GNU Emacs 32.0.50 and Org 9.8.13. The set includes
//! code points that Emacs 32 treats as word constituents and that are
//! unassigned in Unicode 16.0.

use purrdf_lex::terminals::in_ranges;
use purrdf_regex::unicode::CATEGORIES;

/// The table of the general category `name`; a missing name fails the build.
const fn category(name: &str) -> &'static [(u32, u32)] {
    let mut at = 0;
    while at < CATEGORIES.len() {
        let (found, spans) = CATEGORIES[at];
        if found.len() == name.len() && same(found.as_bytes(), name.as_bytes()) {
            return spans;
        }
        at += 1;
    }
    panic!("missing Unicode general category");
}

const fn same(a: &[u8], b: &[u8]) -> bool {
    let mut at = 0;
    while at < a.len() {
        if a[at] != b[at] {
            return false;
        }
        at += 1;
    }
    true
}

/// The general categories behind Emacs `[:alnum:]`: Letter, Mark, `Nd`, `Nl`.
const ALNUM: [&[(u32, u32)]; 4] = [category("L"), category("M"), category("Nd"), category("Nl")];

/// Emacs `[:alnum:]`: Letter, Mark, `Nd` and `Nl`.
pub(crate) fn is_alnum(c: char) -> bool {
    if c.is_ascii() {
        return c.is_ascii_alphanumeric();
    }
    let point = u32::from(c);
    ALNUM.iter().any(|t| in_ranges(point, t))
}

/// A tag character: `[:alnum:]` or one of `_@#%`.
pub(crate) fn is_tag(c: char) -> bool {
    is_alnum(c) || matches!(c, '_' | '@' | '#' | '%')
}

/// A drawer-name character: a word constituent of the Org mode syntax table,
/// `-` or `_`.
pub(crate) fn is_drawer(c: char) -> bool {
    in_ranges(u32::from(c), DRAWER)
}

/// The text between `[#` and `]` of a priority cookie: one ASCII letter of
/// either case, or a number from 0 to 64 without a leading zero.
pub(crate) fn is_priority(p: &str) -> bool {
    match p.as_bytes() {
        [b] => b.is_ascii_alphanumeric(),
        [a @ b'1'..=b'9', b] => b.is_ascii_digit() && (a - b'0') * 10 + (b - b'0') <= 64,
        _ => false,
    }
}

/// Whether `c` has whitespace syntax in an Org mode buffer, the `\\s-` of Org's
/// regular expressions: tab, line feed, form feed, carriage return, space,
/// no-break space, U+2000 to U+200B, narrow no-break space, medium
/// mathematical space and ideographic space (GNU Emacs 32.0.50, Org 9.8.13).
/// Org's keyword, block, property and dynamic-block names end at the first of
/// these, and its `[ \t]` separators are narrower.
pub(crate) fn is_syntax_space(c: char) -> bool {
    in_ranges(u32::from(c), WS)
}

const WS: &[(u32, u32)] = &[
    (0x09, 0x0A),
    (0x0C, 0x0D),
    (0x20, 0x20),
    (0xA0, 0xA0),
    (0x2000, 0x200B),
    (0x202F, 0x202F),
    (0x205F, 0x205F),
    (0x3000, 0x3000),
];

/// Inclusive ranges of drawer-name characters, in order.
#[rustfmt::skip]
const DRAWER: &[(u32, u32)] = &[
    (0x24, 0x25),
    (0x27, 0x27),
    (0x2D, 0x2D),
    (0x30, 0x39),
    (0x41, 0x5A),
    (0x5F, 0x5F),
    (0x61, 0x7A),
    (0x80, 0x9F),
    (0xA5, 0xA5),
    (0xB2, 0xB3),
    (0xB5, 0xB5),
    (0xB7, 0xB7),
    (0xB9, 0xB9),
    (0xC0, 0xD6),
    (0xD8, 0xF6),
    (0xF8, 0x2C6),
    (0x2C8, 0x2C8),
    (0x2CA, 0x2CF),
    (0x2D1, 0x2D7),
    (0x2DC, 0x2DC),
    (0x2DE, 0x383),
    (0x386, 0x5BD),
    (0x5BF, 0x5BF),
    (0x5C1, 0x5C2),
    (0x5C4, 0x5C5),
    (0x5C7, 0xE2E),
    (0xE30, 0xE3E),
    (0xE40, 0xE45),
    (0xE47, 0xE4E),
    (0xE50, 0xE59),
    (0xE5C, 0xEAE),
    (0xEB0, 0xEC5),
    (0xEC7, 0xEFF),
    (0xF0C, 0xF0C),
    (0xF19, 0xF19),
    (0xF20, 0xF33),
    (0xF35, 0xF35),
    (0xF37, 0xF37),
    (0xF40, 0xF7E),
    (0xF80, 0xF84),
    (0xF86, 0xFBD),
    (0xFD0, 0x1360),
    (0x1369, 0x17FF),
    (0x180B, 0x1FFF),
    (0x2027, 0x202E),
    (0x2060, 0x207C),
    (0x207F, 0x208C),
    (0x208F, 0x20AB),
    (0x20AD, 0x2102),
    (0x2104, 0x2108),
    (0x210A, 0x2115),
    (0x2117, 0x2120),
    (0x2123, 0x2152),
    (0x2155, 0x215A),
    (0x215F, 0x218F),
    (0x2450, 0x245F),
    (0x246F, 0x2473),
    (0x24B6, 0x24FF),
    (0x254C, 0x2591),
    (0x2593, 0x259F),
    (0x25A2, 0x25A2),
    (0x25AA, 0x25B1),
    (0x25B4, 0x25B5),
    (0x25B8, 0x25BB),
    (0x25BE, 0x25BF),
    (0x25C2, 0x25C5),
    (0x25C9, 0x25CA),
    (0x25CC, 0x25CD),
    (0x25D2, 0x25EE),
    (0x25F0, 0x2604),
    (0x2607, 0x260D),
    (0x2610, 0x261B),
    (0x261D, 0x261D),
    (0x261F, 0x263F),
    (0x2641, 0x2641),
    (0x2643, 0x265F),
    (0x2662, 0x2662),
    (0x2666, 0x2666),
    (0x266B, 0x266B),
    (0x266E, 0x266E),
    (0x2670, 0x2767),
    (0x276E, 0x276F),
    (0x2776, 0x27E5),
    (0x27EC, 0x2982),
    (0x2999, 0x29FB),
    (0x29FE, 0x29FF),
    (0x2C00, 0x2DFF),
    (0x2E80, 0x2FFF),
    (0x3004, 0x3007),
    (0x301D, 0x30FA),
    (0x30FC, 0x31FF),
    (0x321D, 0x321F),
    (0x322A, 0x325F),
    (0x327C, 0x327D),
    (0x3280, 0x337F),
    (0x3385, 0x3387),
    (0x33CB, 0x33CE),
    (0x33D1, 0x33D2),
    (0x33D4, 0x33D5),
    (0x33D7, 0x33D7),
    (0x33D9, 0x33DA),
    (0x33DE, 0xAADA),
    (0xAAE0, 0xD7FF),
    (0xE000, 0xFD3D),
    (0xFD40, 0xFE34),
    (0xFE45, 0xFE58),
    (0xFE5F, 0xFF00),
    (0xFF10, 0xFF1A),
    (0xFF21, 0xFF3A),
    (0xFF41, 0xFF5A),
    (0xFF66, 0xFFDF),
    (0xFFE4, 0xFFE4),
    (0xFFE6, 0x0001_165F),
    (0x0001_166D, 0x0001_FAFF),
    (0x0001_FC00, 0x0010_FFFF),
];
