// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The character classes that bound Org tags, drawer names and priorities.
//!
//! Each class is an enumerated set, not a Unicode property of the host
//! language. Org reads a tag with `org-tag-re`-style `[[:alnum:]_@#%]+`, and
//! Emacs defines `[:alnum:]` as the general categories Letter, Mark, decimal
//! number (`Nd`) and letter number (`Nl`). A superscript or enclosed digit
//! (`No`) is therefore not a tag character, and a combining mark is. The
//! categories come from the Unicode tables of `purrdf_regex::unicode`.

use purrdf_regex::unicode::CATEGORIES;

/// Whether `c` is in the general category `name` of the Unicode tables.
fn in_category(name: &str, c: char) -> bool {
    CATEGORIES
        .iter()
        .find(|(n, _)| *n == name)
        .is_some_and(|(_, spans)| {
            let point = u32::from(c);
            let at = spans.partition_point(|&(_, hi)| hi < point);
            spans.get(at).is_some_and(|&(lo, _)| lo <= point)
        })
}

/// Emacs `[:alnum:]`: Letter, Mark, `Nd` and `Nl`.
pub(crate) fn is_alnum(c: char) -> bool {
    if c.is_ascii() {
        return c.is_ascii_alphanumeric();
    }
    ["L", "M", "Nd", "Nl"].iter().any(|n| in_category(n, c))
}

/// A tag character: `[:alnum:]` or one of `_@#%`.
pub(crate) fn is_tag(c: char) -> bool {
    is_alnum(c) || matches!(c, '_' | '@' | '#' | '%')
}

/// A drawer-name character: `[:alnum:]`, `_` or `-`.
pub(crate) fn is_drawer(c: char) -> bool {
    is_alnum(c) || matches!(c, '_' | '-')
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
