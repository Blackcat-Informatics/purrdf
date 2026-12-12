// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The character-class bodies that [`super::emit`] splices into emitted
//! Rust regular expression source: the `\i`/`\I`/`\c`/`\C` XML-name classes, the
//! `\s`/`\S`/`\w`/`\W` classes, and the surrogate-range test that decides how
//! `\p{Is…}` block escapes naming the three non-scalar surrogate blocks are
//! emitted.

use std::fmt::Write as _;
use std::sync::OnceLock;

use purrdf_iri::terminals::{xml_name_char_ranges, xml_name_start_char_ranges};

/// Push a single inclusive codepoint range as a Rust regular expression bracket-class
/// member: `\u{lo}` for a one-codepoint range, `\u{lo}-\u{hi}` otherwise.
pub(super) fn push_hex_range(out: &mut String, lo: u32, hi: u32) {
    if lo == hi {
        write!(out, "\\u{{{lo:x}}}").expect("writing to a String cannot fail");
    } else {
        write!(out, "\\u{{{lo:x}}}-\\u{{{hi:x}}}").expect("writing to a String cannot fail");
    }
}

/// Push every range in `ranges` as bracket-class members (see
/// [`push_hex_range`]).
fn push_ranges(out: &mut String, ranges: &[(u32, u32)]) {
    for &(lo, hi) in ranges {
        push_hex_range(out, lo, hi);
    }
}

/// Write the XML 1.0 `NameChar` or `NameStartChar` production as a bracket
/// expression body. The terminal tables include the colon and underscore.
/// Folded bodies have one immutable spelling for each production.
pub(super) fn push_name_class(out: &mut String, chars: bool, folded: bool) {
    static NAME: OnceLock<String> = OnceLock::new();
    static START: OnceLock<String> = OnceLock::new();
    let (ranges, cache) = if chars {
        (xml_name_char_ranges(), &NAME)
    } else {
        (xml_name_start_char_ranges(), &START)
    };
    if folded {
        out.push_str(cache.get_or_init(|| {
            let mut raw = String::with_capacity(ranges.len() * 16);
            push_ranges(&mut raw, ranges);
            fold_class_body(&raw)
        }));
    } else {
        push_ranges(out, ranges);
    }
}

/// Compute the simple-case-fold closure of a Rust regular expression bracket-class
/// **body** and return it in the same form.
///
/// A standalone name escape reuses this closure inside a `(?-i:…)` group.
/// An escape inside a class participates in the surrounding set algebra.
/// See [`super::MAX_FOLDED_CLASS_ESCAPES`].
///
/// Read the folded ranges directly from the same Unicode syntax tables that
/// resolve case-insensitive classes in the matcher.
fn fold_class_body(body: &str) -> String {
    use purrdf_regex::hir::HirKind;
    let hir = purrdf_regex::Parser::default()
        .parse(&format!("(?i)[{body}]"))
        .expect("the canonical XML-name class body always parses");
    let HirKind::Class(class) = hir.kind() else {
        unreachable!("the XML-name class contains multiple Unicode scalars");
    };
    let mut out = String::with_capacity(body.len() + 16);
    for &(lo, hi) in class.ranges() {
        push_hex_range(&mut out, lo, hi);
    }
    out
}

/// XSD `\s ::= [#x20\t\n\r]`, exactly 4 codepoints — Rust's own `\s`
/// is the full Unicode `White_Space` property (25 codepoints
/// including U+00A0/U+3000), which is too wide (§3 of the governing
/// plan).
pub(super) const SPACE_CLASS: &str = "[\\u{9}\\u{a}\\u{d}\\u{20}]";

/// The negated form of [`SPACE_CLASS`], emitted for XSD's `\S`.
pub(super) const NOT_SPACE_CLASS: &str = "[^\\u{9}\\u{a}\\u{d}\\u{20}]";

/// XSD `\w ::= [^\p{P}\p{Z}\p{C}]` — Rust's own `\w` is Perl's
/// alphanumeric-plus-underscore-plus-combining-marks class, a
/// different (and differently-shaped) set.
pub(super) const WORD_CLASS: &str = "[^\\p{P}\\p{Z}\\p{C}]";

/// The negated form of [`WORD_CLASS`], emitted for XSD's `\W`.
pub(super) const NOT_WORD_CLASS: &str = "[\\p{P}\\p{Z}\\p{C}]";

/// Whether `lo..=hi` lies wholly inside the UTF-16 surrogate range
/// `U+D800..=U+DFFF`, whose code points are not Unicode scalar values.
///
/// Tested as a range rather than by block name so it stays correct if a future
/// Unicode revision renames or re-partitions the three surrogate blocks: the
/// property that matters is where the code points are, not what they are
/// called.
pub(super) fn is_surrogate_range(lo: u32, hi: u32) -> bool {
    lo >= 0xD800 && hi <= 0xDFFF
}

#[cfg(test)]
mod tests {
    use super::super::emit::translate;
    use purrdf_iri::terminals::{is_xml_name_char, is_xml_name_start_char};

    fn translated_regex(pattern: &str, dot_all: bool) -> purrdf_regex::Regex {
        let source = translate(pattern, dot_all, false).expect("translate");
        purrdf_regex::Regex::new(&source).unwrap_or_else(|e| panic!("compile {source:?}: {e}"))
    }

    #[test]
    fn i_and_ii_escapes_standalone() {
        let re = translated_regex(r"^\i+$", false);
        assert!(re.is_match("abc"));
        assert!(re.is_match(":a_b"));
        assert!(!re.is_match("1abc"));
        let re_neg = translated_regex(r"^\I$", false);
        assert!(re_neg.is_match("1"));
        assert!(!re_neg.is_match("a"));
    }

    #[test]
    fn i_escape_splices_inside_an_open_class() {
        let re = translated_regex(r"^[\i0-9]+$", false);
        assert!(re.is_match("a1:_9"));
        assert!(!re.is_match("a!b"));
    }

    #[test]
    fn c_and_cc_escapes() {
        let re = translated_regex(r"^\c+$", false);
        assert!(re.is_match("a-1._:"));
        let re_neg = translated_regex(r"^\C$", false);
        assert!(re_neg.is_match("!"));
        assert!(!re_neg.is_match("a"));
    }

    #[test]
    fn s_escape_is_the_four_codepoint_class_not_unicode_whitespace() {
        let re = translated_regex(r"^\s$", false);
        assert!(re.is_match(" "));
        assert!(re.is_match("\t"));
        assert!(re.is_match("\n"));
        assert!(re.is_match("\r"));
        assert!(!re.is_match("\u{A0}")); // NBSP: Unicode whitespace, not XSD's
        assert!(!re.is_match("\u{3000}")); // IDEOGRAPHIC SPACE, ditto
        let re_neg = translated_regex(r"^\S$", false);
        assert!(re_neg.is_match("a"));
        assert!(!re_neg.is_match(" "));
    }

    #[test]
    fn w_escape_excludes_punctuation_separator_other() {
        let re = translated_regex(r"^\w$", false);
        assert!(re.is_match("a"));
        assert!(re.is_match("1"));
        // `_` is Unicode category Pc (Connector Punctuation) -- XSD's
        // `[^\p{P}\p{Z}\p{C}]` formula excludes it, unlike Perl's `\w`.
        assert!(!re.is_match("_"));
        assert!(!re.is_match(" "));
        assert!(!re.is_match("."));
        let re_neg = translated_regex(r"^\W$", false);
        assert!(re_neg.is_match("_"));
        assert!(re_neg.is_match("."));
        assert!(!re_neg.is_match("a"));
    }

    /// The three surrogate blocks hold no Unicode scalar values, so no `&str`
    /// subject can contain one. Emitting the range literally made the engine
    /// refuse `\u{d800}` with a message naming neither the block nor the
    /// reason; the exact answer is the empty set (and its complement).
    #[test]
    fn surrogate_blocks_are_the_empty_set_not_a_parse_error() {
        assert_eq!(
            translate(r"\p{IsHighSurrogates}", false, false).expect("translate"),
            "[^\\s\\S]"
        );
        assert_eq!(
            translate(r"\P{IsLowSurrogates}", false, false).expect("translate"),
            "[\\s\\S]"
        );
        let empty = translated_regex(r"^\p{IsHighSurrogates}$", false);
        assert!(!empty.is_match("a"));
        assert!(!empty.is_match("\u{10000}"));
        let all = translated_regex(r"^\P{IsHighSurrogates}$", false);
        assert!(all.is_match("a"));
        assert!(all.is_match("\n"), "the complement is every scalar value");

        // Composes by union inside an enclosing class like any other block.
        let union = translated_regex(r"^[\p{IsHighSurrogates}\p{IsBasicLatin}]+$", false);
        assert!(union.is_match("abc"));
        assert!(!union.is_match("\u{3b1}"));

        // A neighbouring non-surrogate block is unaffected by the carve-out.
        let latin = translated_regex(r"^\p{IsBasicLatin}$", false);
        assert!(latin.is_match("A"));
        assert!(!latin.is_match("\u{e9}"));
    }

    /// `\i` must match EXACTLY XML 1.0 `NameStartChar` and `\c` exactly XML 1.0
    /// `NameChar`, as those productions are spelled once in
    /// [`purrdf_iri::terminals`] and reached here through the composed range
    /// accessors — `is_xml_name_start_char` and `is_xml_name_char` are the
    /// predicates over the same tables, so this pins the emitted class to the
    /// shared terminal rather than to a second transcription that merely
    /// agrees today.
    ///
    /// A full sweep over all ~1.1M scalar values checks both directions,
    /// and it is the only shape that proves the class is exact in BOTH
    /// directions: a hand-patched suffix could drop a range's boundary scalar
    /// without any sampled vector noticing. Boundary codepoints of every range
    /// are exercised by construction since the sweep is exhaustive, not
    /// sampled.
    #[test]
    fn i_and_c_escapes_match_the_shared_xml_name_terminals_exactly() {
        let i_re = translated_regex(r"^\i$", false);
        let c_re = translated_regex(r"^\c$", false);
        for cp in 0_u32..=0x0010_FFFF {
            if (0xD800..=0xDFFF).contains(&cp) {
                continue; // surrogates: not representable as a `char`
            }
            let c = char::from_u32(cp).expect("valid scalar value");
            let s = c.to_string();
            assert_eq!(
                i_re.is_match(&s),
                is_xml_name_start_char(c),
                "\\i mismatch at U+{cp:04X} {c:?}"
            );
            assert_eq!(
                c_re.is_match(&s),
                is_xml_name_char(c),
                "\\c mismatch at U+{cp:04X} {c:?}"
            );
        }
    }

    /// Apply the global fold to the raw XML name class for comparison
    /// with the cached fold emitted in a local group.
    fn old_i_regex(pattern: &str, dot_all: bool) -> purrdf_regex::Regex {
        let source = translate(pattern, dot_all, false).expect("translate (old path)");
        purrdf_regex::Regex::new(&format!("(?i){source}")).expect("compile old-path regex")
    }

    /// Assert two single-character-class regexes accept exactly the same
    /// scalars, over the whole Unicode scalar space (surrogates excluded).
    fn assert_same_scalar_language(
        new: &purrdf_regex::Regex,
        old: &purrdf_regex::Regex,
        label: &str,
    ) {
        for cp in 0_u32..=0x0010_FFFF {
            if (0xD800..=0xDFFF).contains(&cp) {
                continue; // surrogates: not representable as a `char`
            }
            let c = char::from_u32(cp).expect("valid scalar value");
            let s = c.to_string();
            assert_eq!(
                new.is_match(&s),
                old.is_match(&s),
                "{label} mismatch at U+{cp:04X} {c:?}"
            );
        }
    }

    /// The pre-folded `(?-i:…)` rewrite must not change the matched language
    /// for `\i`, `\I`, `\c`, `\C` — standalone, spliced inside a class, and as
    /// a class-subtraction operand. Each new `compile(.., "i")` is compared
    /// against the old translation over the whole scalar space, so a
    /// case-fold closure that dropped or added a single scalar fails here.
    #[test]
    fn name_escapes_under_i_match_the_old_language_exactly() {
        for pattern in [
            r"^\i$",
            r"^\I$",
            r"^\c$",
            r"^\C$",
            r"^[\i0-9]+$",
            r"^[a-z-[\c]]+$",
            r"^[^\i x]+$",
        ] {
            let new = super::super::compile(pattern, "i").expect("compile under i");
            let old = old_i_regex(pattern, false);
            assert_same_scalar_language(new.as_regex(), &old, pattern);
        }
    }
}
