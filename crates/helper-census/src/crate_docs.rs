// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The optimization-guide gate: every package directory under `crates/` and
//! `bindings/` ships an `OPTIMIZATIONS.md`, and every row of the crate table in
//! `docs/HOW_TO_OPTIMIZE.md` links a file that exists.

use std::path::Path;

use crate::source::{Disk, Tree};

/// The package roots searched for a manifest.
const ROOTS: &[&str] = &["crates", "bindings"];
/// The manifests that make a directory a package.
const MANIFESTS: &[&str] = &["Cargo.toml", "pyproject.toml"];
/// The per-package optimization guide.
const GUIDE: &str = "OPTIMIZATIONS.md";
/// The summary guide whose crate table is checked.
const SUMMARY: &str = "docs/HOW_TO_OPTIMIZE.md";

/// Check the checkout at `root`; print the verdict and return the exit code.
pub(crate) fn run(root: &Path) -> Result<std::process::ExitCode, String> {
    let problems = check(&Disk {
        root: root.to_path_buf(),
    });
    if problems.is_empty() {
        println!("crate docs: every package ships {GUIDE} and every {SUMMARY} row resolves");
        return Ok(std::process::ExitCode::SUCCESS);
    }
    Err(format!(
        "{} problem(s):\n  {}\nAdd the missing {GUIDE} (see {SUMMARY}) or fix the table link.",
        problems.len(),
        problems.join("\n  ")
    ))
}

/// Every violation found in `tree`, in a stable order.
pub(crate) fn check(tree: &dyn Tree) -> Vec<String> {
    let mut problems = Vec::new();
    for root in ROOTS {
        for (name, is_directory) in tree.list(root) {
            if !is_directory {
                continue;
            }
            let directory = format!("{root}/{name}");
            let is_package = tree
                .list(&directory)
                .iter()
                .any(|(entry, dir)| !dir && MANIFESTS.contains(&entry.as_str()));
            if is_package && tree.read(&format!("{directory}/{GUIDE}")).is_none() {
                problems.push(format!("{directory} has no {GUIDE}"));
            }
        }
    }
    match tree.read(SUMMARY) {
        None => problems.push(format!("{SUMMARY} is missing")),
        Some(text) => {
            for target in table_links(&text) {
                let path = resolve(&target);
                if tree.read(&path).is_none() {
                    problems.push(format!("{SUMMARY} links {target}, which does not exist"));
                }
            }
        }
    }
    problems
}

/// The link targets naming an `OPTIMIZATIONS.md` in table rows of `text`.
fn table_links(text: &str) -> Vec<String> {
    let mut targets = Vec::new();
    for line in text
        .lines()
        .filter(|line| line.trim_start().starts_with('|'))
    {
        let mut rest = line;
        while let Some(start) = rest.find("](") {
            rest = &rest[start + 2..];
            let Some(end) = rest.find(')') else { break };
            let target = rest[..end].split('#').next().unwrap_or_default();
            if target.ends_with(GUIDE) {
                targets.push(target.to_owned());
            }
            rest = &rest[end..];
        }
    }
    targets
}

/// The repository-relative path of a table link. The table sits in `docs/`, so a
/// guide link is `../<directory>/OPTIMIZATIONS.md`; any other spelling is not a
/// path this check can vouch for and is reported as missing.
fn resolve(target: &str) -> String {
    target
        .strip_prefix("../")
        .filter(|rest| !rest.contains("../") && !rest.starts_with('/'))
        .map_or_else(|| format!("(not a ../ link) {target}"), str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::check;
    use crate::source::Memory;

    fn tree(files: &[(&str, &str)]) -> Memory {
        Memory {
            files: files
                .iter()
                .map(|(path, text)| ((*path).to_owned(), (*text).to_owned()))
                .collect(),
        }
    }

    const TABLE: &str = "| Crate | Guide |\n|---|---|\n| a | [a](../crates/a/OPTIMIZATIONS.md) |\n";

    /// A package without a guide, and a table row linking a missing file, are
    /// each named; the documented neighbour is not.
    #[test]
    fn missing_guides_and_dead_table_links_are_named_and_neighbours_pass() {
        let passing = tree(&[
            ("crates/a/Cargo.toml", ""),
            ("crates/a/OPTIMIZATIONS.md", ""),
            ("bindings/py/pyproject.toml", ""),
            ("bindings/py/OPTIMIZATIONS.md", ""),
            ("crates/notes/readme.txt", ""),
            ("docs/HOW_TO_OPTIMIZE.md", TABLE),
        ]);
        assert_eq!(check(&passing), Vec::<String>::new());

        let failing = tree(&[
            ("crates/a/Cargo.toml", ""),
            ("crates/a/OPTIMIZATIONS.md", ""),
            ("crates/b/Cargo.toml", ""),
            ("bindings/py/pyproject.toml", ""),
            (
                "docs/HOW_TO_OPTIMIZE.md",
                "| a | [a](../crates/a/OPTIMIZATIONS.md) |\n| c | [c](../crates/c/OPTIMIZATIONS.md#x) |\n",
            ),
        ]);
        let problems = check(&failing);
        assert_eq!(problems.len(), 3, "{problems:?}");
        assert!(problems.iter().any(|p| p.starts_with("crates/b ")));
        assert!(problems.iter().any(|p| p.starts_with("bindings/py ")));
        assert!(
            problems
                .iter()
                .any(|p| p.contains("../crates/c/OPTIMIZATIONS.md"))
        );
    }

    /// The summary must exist: a tree without it fails.
    #[test]
    fn a_missing_summary_fails() {
        assert_eq!(
            check(&tree(&[
                ("crates/a/Cargo.toml", ""),
                ("crates/a/OPTIMIZATIONS.md", "")
            ]))
            .len(),
            1
        );
    }
}
