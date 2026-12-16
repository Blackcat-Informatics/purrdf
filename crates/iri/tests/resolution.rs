// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! RFC-3986 §5.4 reference-resolution conformance.
//!
//! Source of truth: RFC-3986 §5.4.1 (normal examples) and §5.4.2 (abnormal
//! examples), the normative table with base `http://a/b/c/d;p?q`. This is the
//! canonical committed ground truth for [`purrdf_iri::Iri::resolve`] — it is the
//! same table every conformant URI library is measured against. See
//! `tests/PROVENANCE.md` for the full source map of the IRI conformance corpus.

#[path = "support/vectors.rs"]
mod vectors;

use purrdf_iri::parse;

const BASE: &str = "http://a/b/c/d;p?q";

fn resolve(reference: &str) -> String {
    parse(BASE)
        .expect("base parses")
        .resolve(reference)
        .unwrap_or_else(|e| panic!("resolve({reference:?}) failed: {e}"))
        .as_str()
        .to_owned()
}

/// Grade every `(reference, expected)` pair of one RFC table, then assert that
/// all of them resolved to the transcribed target.
fn check_table(table: &str, cases: &[(&str, &str)]) {
    let mut wrong = Vec::new();
    for (reference, expected) in cases {
        let resolved = resolve(reference);
        let ok = &resolved == expected;
        vectors::vector(
            "resolution.rs",
            table,
            reference,
            if ok {
                "resolved"
            } else {
                "resolved-differently"
            },
            ok,
        );
        if !ok {
            wrong.push(format!(
                "{reference:?} gave {resolved:?}, expected {expected:?}"
            ));
        }
    }
    assert!(wrong.is_empty(), "{wrong:?}");
}

#[test]
fn rfc3986_5_4_1_normal_examples() {
    let cases: &[(&str, &str)] = &[
        ("g:h", "g:h"),
        ("g", "http://a/b/c/g"),
        ("./g", "http://a/b/c/g"),
        ("g/", "http://a/b/c/g/"),
        ("/g", "http://a/g"),
        ("//g", "http://g"),
        ("?y", "http://a/b/c/d;p?y"),
        ("g?y", "http://a/b/c/g?y"),
        ("#s", "http://a/b/c/d;p?q#s"),
        ("g#s", "http://a/b/c/g#s"),
        ("g?y#s", "http://a/b/c/g?y#s"),
        (";x", "http://a/b/c/;x"),
        ("g;x", "http://a/b/c/g;x"),
        ("g;x?y#s", "http://a/b/c/g;x?y#s"),
        ("", "http://a/b/c/d;p?q"),
        (".", "http://a/b/c/"),
        ("./", "http://a/b/c/"),
        ("..", "http://a/b/"),
        ("../", "http://a/b/"),
        ("../g", "http://a/b/g"),
        ("../..", "http://a/"),
        ("../../", "http://a/"),
        ("../../g", "http://a/g"),
    ];
    check_table("rfc3986_5_4_1_normal_examples", cases);
}

#[test]
fn rfc3986_5_4_2_abnormal_examples() {
    let cases: &[(&str, &str)] = &[
        // Extra "../" that would back up past the root are ignored.
        ("../../../g", "http://a/g"),
        ("../../../../g", "http://a/g"),
        // Dot-segments where a complete path segment was expected.
        ("/./g", "http://a/g"),
        ("/../g", "http://a/g"),
        ("g.", "http://a/b/c/g."),
        (".g", "http://a/b/c/.g"),
        ("g..", "http://a/b/c/g.."),
        ("..g", "http://a/b/c/..g"),
        // Nonsensical but legal dot-segment sequences.
        ("./../g", "http://a/b/g"),
        ("./g/.", "http://a/b/c/g/"),
        ("g/./h", "http://a/b/c/g/h"),
        ("g/../h", "http://a/b/c/h"),
        ("g;x=1/./y", "http://a/b/c/g;x=1/y"),
        ("g;x=1/../y", "http://a/b/c/y"),
        // Dot-segments only matter in the path, not in query or fragment.
        ("g?y/./x", "http://a/b/c/g?y/./x"),
        ("g?y/../x", "http://a/b/c/g?y/../x"),
        ("g#s/./x", "http://a/b/c/g#s/./x"),
        ("g#s/../x", "http://a/b/c/g#s/../x"),
        // Strict resolution: a same-scheme reference is NOT treated as relative.
        ("http:g", "http:g"),
    ];
    check_table("rfc3986_5_4_2_abnormal_examples", cases);
}

#[test]
fn resolve_requires_absolute_base() {
    // A relative base (no scheme) cannot resolve a reference.
    let rel = parse("/b/c/d").expect("relative ref parses");
    let err = rel
        .resolve("x")
        .expect_err("relative base must be rejected");
    let rendered = format!("{err}");
    assert!(
        rendered.starts_with("base IRI is not absolute (no scheme): \"/b/c/d\""),
        "{rendered:?}"
    );
    // The remedy is part of the rendered message, not a field a consumer has to
    // remember to fetch — every surface prints `{err}` and nothing else.
    assert!(
        rendered.ends_with(err.remedy_hint().expect("a scheme-less base has a remedy")),
        "{rendered:?}"
    );
}
