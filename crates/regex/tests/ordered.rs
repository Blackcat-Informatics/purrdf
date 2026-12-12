// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
//! Search order, UTF-8 positions, symbolic sets and resource ceilings.

use purrdf_regex::Regex;

#[test]
fn ordered_alternatives_restore_groups_and_choose_the_first_viable_span() {
    for (pattern, input, expected) in [
        ("(a|ab)(b?)", "ab", vec![Some("ab"), Some("a"), Some("b")]),
        ("(ab|a)(b?)", "ab", vec![Some("ab"), Some("ab"), Some("")]),
        (
            "(a+?)(a+)",
            "éaaa",
            vec![Some("aaa"), Some("a"), Some("aa")],
        ),
        (
            "(a*)(ab)",
            "aaab",
            vec![Some("aaab"), Some("aa"), Some("ab")],
        ),
        ("((a)|b)*", "aba", vec![Some("aba"), Some("a"), Some("a")]),
        ("((a)|b)*", "ab", vec![Some("ab"), Some("b"), Some("a")]),
        ("(a(b))?a", "ac", vec![Some("a"), None, None]),
        ("(a?)*", "b", vec![Some(""), Some("")]),
        ("(a)ab", "aaab", vec![Some("aab"), Some("a")]),
        (
            "(a+)(b+)a",
            "aaabbba",
            vec![Some("aaabbba"), Some("aaa"), Some("bbb")],
        ),
    ] {
        let re = Regex::new(pattern).unwrap();
        let found = re.captures(input).unwrap();
        assert_eq!(
            (0..found.len())
                .map(|i| found.get(i).map(purrdf_regex::Match::as_str))
                .collect::<Vec<_>>(),
            expected,
            "/{pattern}/"
        );
    }
    let re = Regex::new("a*").unwrap();
    assert_eq!(
        re.find_iter("aé!")
            .map(purrdf_regex::Match::range)
            .collect::<Vec<_>>(),
        [0..1, 3..3, 4..4]
    );
    assert_eq!(re.replace_literal("aé!", "$"), "$é$!$");
}

#[test]
fn boolean_reductions_preserve_the_ordered_language_at_all_boundaries() {
    let long = format!("{}漢字abbc c", "é".repeat(90));
    for atom in [
        "a", "(a?)", "(a|ab|b)", "(?:aa|a)", "(a|)", "(b*)", r"(\p{L})", "[a-z]", "(🍐)",
    ] {
        for count in ["", "?", "*", "*?", "+", "{0,2}", "{1,3}?", "{2,}"] {
            for tail in ["", "(b|a)", "$", "c"] {
                let pattern = format!("{atom}{count}{tail}");
                let re = Regex::new(&pattern).unwrap();
                for input in [
                    "",
                    "a",
                    "ab",
                    "aba",
                    "aaabbb",
                    "a\nb\n",
                    "éaba",
                    "É漢字",
                    "a\r\nb",
                    "\u{212a}1",
                    "🍐🍐",
                    "abc12",
                    "éé1",
                    &long,
                ] {
                    for offset in input
                        .char_indices()
                        .map(|(at, _)| at)
                        .take(4)
                        .chain([input.len()])
                    {
                        assert_eq!(
                            re.is_match_at(input, offset),
                            re.find_at(input, offset).is_some(),
                            "/{pattern}/ at {offset} on {input:?}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
#[allow(
    clippy::literal_string_with_formatting_args,
    reason = "Unicode Age property values use a colon and a version inside braces"
)]
fn modes_and_character_set_operators_apply_before_repetition() {
    for (pattern, yes, no) in [
        (r"(?i)^[a-z&&[^aeiou]]+$", "b\u{212a}", "a"),
        (r"^[a-z--[aeiou]]+$", "bc", "be"),
        (r"^[a-c~~b-d]+$", "ad", "b"),
        (r"^[[:alpha:]\d]+$", "a８", "é"),
        (r"^(?i:k)(?-i:q)$", "\u{212a}q", "KQ"),
        (r"(?x)^a{ 2 , 3 }$", "aaa", "a"),
        (r"(?x)^[a - ]$", "-", "b"),
        (r"(?mR)^abc$", "x\r\nabc\r\n", "xabc\n"),
        (r"\bcat\b", "cat!", "écat"),
        (r"(?-u:\b)cat", "écat", "acat"),
        (r"^\p{Greek}+$", "Σλ", "a"),
        (r"^\p{sc=Hira}$", "あ", "ー"),
        (r"^\p{Script_Extensions:Hiragana}$", "ー", "λ"),
        ("^\\p{Script\u{2002}Extensions:Hiragana}$", "ー", "λ"),
        (r"^\p{Alphabetic}$", "Ⓐ", "1"),
        (r"^\p{Emoji}$", "🍐", "a"),
        (r"^\p{Age:6.0}+$", "a😁", "😀"),
        (r"^\p{Age=V6_1}$", "😀", "🦀"),
        (r"^\p{GCB=Extend}$", "\u{301}", "A"),
        (r"^\p{Word_Break=ALetter}$", "é", "3"),
        (r"^\p{Sentence_Break=Other}$", "🍐", "A"),
        (r"^\p{Letter}+$", "é漢", "1"),
        (r"^(\x{1f350}|\u00e9)+$", "🍐é", "1"),
    ] {
        let re = Regex::new(pattern).unwrap();
        assert!(re.is_match(yes), "{pattern}");
        assert!(!re.is_match(no), "{pattern}");
    }
    assert_eq!(Regex::new("(?é:a)").unwrap_err().offset(), Some(2));
    for (bad, good) in [
        ("(?é:a)", "(?i:a)"),
        ("(", "()"),
        ("[z-a]", "[a-z]"),
        ("a{3,1}", "a{1,3}"),
        (r"\p{xx}", r"\p{L}"),
        (r"\p{Age:6.4}", r"\p{Age:6.3}"),
        (r"\x{+41}", r"\x{41}"),
        ("(?<a>x)(?<a>y)", "(?<a>x)(?<b>y)"),
        (r"\1", r"\\1"),
        ("(?-u:.)", "(?-u:[a-z])"),
    ] {
        assert!(Regex::new(bad).unwrap_err().offset().is_some(), "{bad}");
        assert!(Regex::new(good).is_ok(), "{good}");
    }
}

#[test]
fn mandatory_suffix_bounds_the_search_without_changing_captures() {
    let prefix = "ab".repeat(4096);
    let input = format!("{prefix}c");
    let re = Regex::new("(ab){1,100}c").unwrap();
    assert!(!re.is_match(&prefix));
    assert!(re.is_match(&input));
    let mut limits = purrdf_regex::MatchLimits {
        steps: input.len() as u64,
        states: 1,
    };
    assert!(re.try_is_match(&input, &mut limits).is_err());
    assert_eq!(limits.steps, 0);
    limits.steps = input.len() as u64 + 1;
    assert_eq!(re.try_is_match(&input, &mut limits), Ok(true));
    limits.steps = prefix.len() as u64 + 1;
    assert_eq!(re.try_is_match(&prefix, &mut limits), Ok(false));
    let m = re.captures(&input).unwrap();
    assert_eq!(m.get(0).unwrap().range(), 7992..8193);
    assert_eq!(m.get(1).unwrap().range(), 8190..8192);
    assert!(!re.is_match_at(&input, 8191));
}

#[test]
fn a_counted_program_refuses_before_expanding_unbounded_storage() {
    for (n, admitted) in [(16, true), (8192, false)] {
        let set = format!("[{}]", r"\p{L}".repeat(n));
        assert_eq!(Regex::new(&set).is_ok(), admitted);
    }
    let run = Regex::new("^[a-z]{1000000}$").unwrap();
    let input = "a".repeat(1_000_000);
    assert!(run.is_match(&input));
    assert!(!run.is_match(&input[1..]));
    assert!(matches!(
        Regex::new("a{1000000}"),
        Err(purrdf_regex::Error::CompiledTooBig(_))
    ));
    assert!(Regex::new("a{1000}").unwrap().is_match(&"a".repeat(1000)));
}

#[test]
fn named_replacements_resolve_greedy_references_and_reset_absent_groups() {
    let pattern = r"(?<word>\p{L}+)(?:-(?<n>\d+))?";
    let input = "é-42 abc def-7";
    let actual = Regex::new(pattern).unwrap();
    assert!(actual.capture_names().eq([None, Some("word"), Some("n")]));
    assert_eq!(
        actual.splitn(input, 2).collect::<Vec<_>>(),
        ["", " abc def-7"]
    );
    assert_eq!(
        actual.replace_all(input, "$word:$n $$ $0"),
        "é:42 $ é-42 abc: $ abc def:7 $ def-7"
    );
    assert_eq!(
        actual.replacen(input, 1, "$2a ${1}a ${n}! $missing"),
        " éa 42!  abc def-7"
    );
    let mut slots = actual.capture_locations();
    actual.captures_read(&mut slots, input).unwrap();
    assert_eq!(slots.get(2), Some((3, 5)));
    let erased = Regex::new("é(?<never>z){0}").unwrap();
    assert!(erased.capture_names().eq([None, Some("never")]));
    erased.captures_read(&mut slots, input).unwrap();
    assert_eq!(slots.get(0), Some((0, 2)));
    assert_eq!(slots.get(1), None);
    assert!(actual.captures_read_at(&mut slots, input, 1).is_none());
    assert_eq!(slots.get(2), None);
}
