// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

pub(super) const BASE: &str = "http://example.org/a/b/c/d/e/f/g/h?q=1";
pub(super) const TARGET: &str = "http://example.org/a/b/c/d/e/f/images/猫.png";
pub(super) const RELATIVE: &str = "../images/猫.png";

pub(super) const CASES: &[(&str, &str, &str)] = &[
    ("relative", "item", "http://example.org/a/b/c/d/e/f/g/item"),
    ("parent", "../item", "http://example.org/a/b/c/d/e/f/item"),
    (
        "fragment",
        "#id",
        "http://example.org/a/b/c/d/e/f/g/h?q=1#id",
    ),
    (
        "absolute",
        "https://example.org/a/../b",
        "https://example.org/a/../b",
    ),
];
