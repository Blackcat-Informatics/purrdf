// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
//! Count retired user instructions and allocator traffic for identical
//! compile, first search, repeated search and ordered capture requests.
//! Run with cargo bench -p purrdf-core --bench regex_counts -- --counts.

use purrdf_core::xsd_regex::{
    compile,
    xpath::{Limits, compile_compatibility_with_storage},
};
use purrdf_lex::allocation::Resident;
use purrdf_testkit::bench::counter::{CountRows, CountWindow, run_prepared_count_rows};
use std::hint::black_box;

#[global_allocator]
static ALLOCATOR: thin_rust_alloc_probe::CountingAllocator =
    thin_rust_alloc_probe::CountingAllocator;

macro_rules! rows {
    ($($label:literal),+) => { &[$(
        concat!($label,"_compile_native"),
        concat!($label,"_first_native"),
        concat!($label,"_first_xpath"), concat!($label,"_first_xsd"),
        concat!($label,"_warm_xpath"), concat!($label,"_warm_xsd"),
        concat!($label,"_warm_native"),
    )+ "name_first_xpath", "name_first_xsd", "name_warm_xpath", "name_warm_xsd",
        "capture_warm_native",
        "capture_reuse_native",
        "erased_reuse_native",
        "anchored_metered",
        "sparse_warm_native",
        "sparse_metered",
        "replace_warm_native"] };
}

fn sample(row: &str, count: usize, window: &CountWindow<'_>) -> (u64, String) {
    let (case, mode) = row.split_once('_').expect("declared row");
    let sparse;
    let completed;
    let erased;
    let (pattern, hit, miss) = match case {
        "erased" => {
            erased = format!("{}(?:a{{70000}}|b)", "(x){0}".repeat(20_000));
            (erased.as_str(), "b", "x")
        }
        "anchored" => {
            completed = format!("{}b", "a".repeat(64));
            sparse = "b".repeat(1000);
            ("^a{64}b", completed.as_str(), sparse.as_str())
        }
        "sparse" => {
            sparse = "ab".repeat(4096);
            completed = format!("{sparse}c");
            ("(ab){1,100}c", completed.as_str(), sparse.as_str())
        }
        "name" => (r"^\i\c*$", "Élément_01", "01Élément"),
        "ascii" => (r"^[a-z0-9]+$", "somedata0123456789", "somedata012345678!"),
        "category" => (r"^\p{L}+$", "漢字élève", "漢字élève1"),
        "prefix" => (
            r"^http://example\.org/",
            "http://example.org/resource/document/001",
            "http://exemplar.net/resource/document/002",
        ),
        "literal" => (
            "needle",
            "this is an ordinary sentence with a needle",
            "this is an ordinary sentence without a hit",
        ),
        "counted" => (r"^[a-z]{8,12}[0-9]{2}$", "abcdefghijk12", "abcdefghijk1a"),
        "branch" => (r"(?:ab|aa|[0-9])+z", "aaabaaz", "aaabaaa"),
        "capture" | "replace" => (r"([a-z]+)-(\d+)", "item-42 item-17", "item-x"),
        _ => unreachable!("declared case"),
    };
    let inputs = [hit, miss];
    let run = |call: &mut dyn FnMut(&str) -> usize| {
        window(Box::new(move || {
            (0..count).fold(0, |sum, i| {
                sum + black_box(call(black_box(inputs[i % 2]))) as u64
            })
        }))
    };
    if mode.ends_with("_xpath") || mode.ends_with("_xsd") {
        let flags = if case == "name" { "i" } else { "" };
        let limits = Limits::without_presets();
        let build = || {
            compile_compatibility_with_storage(
                black_box(pattern),
                black_box(flags),
                limits,
                Resident,
            )
            .unwrap()
        };
        let xsd = compile(pattern, flags).unwrap();
        let xpath = build();
        for (s, expected) in [(hit, true), (miss, false)] {
            assert_eq!(xsd.is_match(s), expected);
            assert_eq!(
                *xpath
                    .value()
                    .is_match_with_storage(s, limits, Resident)
                    .unwrap()
                    .value(),
                expected
            );
        }
        return match mode {
            "first_xpath" => run(&mut |s| {
                usize::from(
                    *build()
                        .value()
                        .is_match_with_storage(s, limits, Resident)
                        .unwrap()
                        .value(),
                )
            }),
            "first_xsd" => run(&mut |s| {
                usize::from(
                    compile(black_box(pattern), black_box(flags))
                        .unwrap()
                        .is_match(s),
                )
            }),
            "warm_xpath" => run(&mut |s| {
                usize::from(
                    *xpath
                        .value()
                        .is_match_with_storage(s, limits, Resident)
                        .unwrap()
                        .value(),
                )
            }),
            "warm_xsd" => run(&mut |s| usize::from(xsd.is_match(s))),
            _ => unreachable!("declared dialect"),
        };
    }
    let native = purrdf_regex::Regex::new(pattern).unwrap();

    for (s, expected) in [(hit, true), (miss, false)] {
        assert_eq!(native.is_match(s), expected);
        assert_eq!(native.find(s).is_some(), expected);
        if case == "capture" || case == "replace" {
            assert_eq!(
                native.replace_literal(s, "$"),
                if expected { "$ $" } else { s }
            );
        }
    }
    match (case, mode) {
        ("capture", "warm_native") => run(&mut |s| native.captures(s).map_or(0, |c| c[2].len())),
        ("erased", "reuse_native") => {
            let mut locations = native.capture_locations();
            native.captures_read(&mut locations, hit).unwrap();
            assert_eq!(locations.get(20_000), None);
            run(&mut |s| {
                native
                    .captures_read(&mut locations, s)
                    .map_or(0, purrdf_regex::Match::end)
            })
        }
        ("capture", "reuse_native") => {
            let mut locations = native.capture_locations();
            native.captures_read(&mut locations, hit).unwrap();
            run(&mut |s| {
                native.captures_read(&mut locations, s).map_or(0, |_| {
                    let (start, end) = locations.get(2).unwrap();
                    end - start
                })
            })
        }
        ("replace", "warm_native") => run(&mut |s| native.replace_literal(s, "$").len()),
        ("sparse" | "anchored", "metered") => run(&mut |s| {
            let mut limits = purrdf_regex::MatchLimits::default();
            usize::from(native.try_is_match(s, &mut limits).unwrap())
        }),
        (_, "compile_native") => run(&mut |_| {
            black_box(purrdf_regex::Regex::new(black_box(pattern)).unwrap()).captures_len()
        }),
        (_, "first_native") => run(&mut |s| {
            usize::from(
                purrdf_regex::Regex::new(black_box(pattern))
                    .unwrap()
                    .is_match(s),
            )
        }),
        (_, "warm_native") => run(&mut |s| usize::from(native.is_match(s))),
        _ => unreachable!("declared phase"),
    }
}

fn main() {
    let spec = CountRows {
        bench: "regex_counts",
        rows: rows!(
            "ascii", "category", "prefix", "literal", "counted", "branch"
        ),
        size: ("PURRDF_REGEX_ROWS", 128),
        samples: "PURRDF_REGEX_SAMPLES",
    };
    run_prepared_count_rows(&spec, &sample, &|work| {
        thin_rust_alloc_probe::whole_process_report(work)
    });
}
