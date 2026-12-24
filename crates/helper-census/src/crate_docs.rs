// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The optimization-guide gate: every package directory under `crates/` and
//! `bindings/` ships an `OPTIMIZATIONS.md`, and every row of the crate table in
//! `docs/HOW_TO_OPTIMIZE.md` links a file that exists. The book half of the gate
//! (`crate::book_guides::check`) runs with it.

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
/// What a table link starts with to leave `docs/` for the repository root.
const LINK_PREFIX: &str = "../";

/// Check the checkout at `root`; print the verdict and return the exit code.
pub(crate) fn run(root: &Path) -> Result<std::process::ExitCode, String> {
    let disk = Disk {
        root: root.to_path_buf(),
    };
    let mut problems = check(&disk);
    problems.extend(crate::book_guides::check(&disk));
    if problems.is_empty() {
        println!(
            "crate docs: every package ships {GUIDE}, every {SUMMARY} row resolves, and the book \
             lists and every crate root links exactly those pages"
        );
        return Ok(std::process::ExitCode::SUCCESS);
    }
    Err(format!(
        "{} problem(s):\n  {}\nAdd the missing {GUIDE} (see {SUMMARY}), fix the table link, or make the book listing and the crate-root link match the packages.",
        problems.len(),
        problems.join("\n  ")
    ))
}

/// The package directories (`crates/<name>`, `bindings/<name>`) of `tree`: a
/// directory holding a manifest, in a stable order.
pub(crate) fn packages(tree: &dyn Tree) -> Result<Vec<String>, String> {
    let mut packages = Vec::new();
    for root in ROOTS {
        for (name, is_directory) in tree.list(root).map_err(|e| e.to_string())? {
            if !is_directory {
                continue;
            }
            let directory = format!("{root}/{name}");
            if tree
                .list(&directory)
                .map_err(|e| e.to_string())?
                .iter()
                .any(|(entry, dir)| !dir && MANIFESTS.contains(&entry.as_str()))
            {
                packages.push(directory);
            }
        }
    }
    Ok(packages)
}

/// Every violation found in `tree`, in a stable order.
pub(crate) fn check(tree: &dyn Tree) -> Vec<String> {
    let mut problems = Vec::new();
    let packages = match packages(tree) {
        Ok(packages) => packages,
        Err(error) => return vec![error],
    };
    for directory in &packages {
        if let Err(error) = tree.read(&format!("{directory}/{GUIDE}")) {
            problems.push(format!("{directory} has no {GUIDE}: {error}"));
        }
    }
    let text = match tree.read(SUMMARY) {
        Ok(text) => text,
        Err(error) => {
            problems.push(error.to_string());
            return problems;
        }
    };
    let rows = table_links(&text, &mut problems);
    for package in &packages {
        let wanted = format!("{package}/{GUIDE}");
        let count = rows.iter().filter(|row| **row == wanted).count();
        if count != 1 {
            problems.push(format!(
                "{SUMMARY} has {count} rows linking {wanted}; it needs exactly one"
            ));
        }
    }
    for row in rows {
        let own = row
            .strip_suffix(&format!("/{GUIDE}"))
            .is_some_and(|directory| packages.iter().any(|package| package == directory));
        if !own {
            problems.push(format!(
                "{SUMMARY} links {row}, which is not a package's own {GUIDE}"
            ));
        }
    }
    problems
}

/// The repository-relative link target of each data row of the crate table in
/// `text`; a row without a link is recorded in `problems`.
fn table_links<'a>(text: &'a str, problems: &mut Vec<String>) -> Vec<&'a str> {
    let mut targets = Vec::new();
    let rows = text
        .lines()
        .filter(|line| line.trim_start().starts_with('|'))
        .skip(1);
    for line in rows {
        if line.chars().all(|c| matches!(c, '|' | '-' | ':' | ' ')) {
            continue;
        }
        let target = line
            .split_once("](")
            .and_then(|(_, rest)| rest.split_once(')'))
            .map(|(target, _)| target.split('#').next().unwrap_or_default());
        match target.map(|target| target.strip_prefix(LINK_PREFIX).unwrap_or(target)) {
            Some(path) => targets.push(path),
            None => problems.push(format!("{SUMMARY} has a table row with no link: {line}")),
        }
    }
    targets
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

    const HEAD: &str = "| Package | Guide | Opt-in |\n|---|---|---|\n";

    fn table(rows: &[&str]) -> String {
        let mut text = HEAD.to_owned();
        for row in rows {
            text.push_str("| `p` | [g](");
            text.push_str(row);
            text.push_str(") | x |\n");
        }
        text
    }

    fn packages() -> Vec<(&'static str, &'static str)> {
        vec![
            ("crates/a/Cargo.toml", ""),
            ("crates/a/OPTIMIZATIONS.md", ""),
            ("bindings/py/pyproject.toml", ""),
            ("bindings/py/OPTIMIZATIONS.md", ""),
            ("crates/notes/readme.txt", ""),
        ]
    }

    fn with_summary(summary: &str) -> Vec<String> {
        let mut files = packages();
        files.push(("docs/HOW_TO_OPTIMIZE.md", summary));
        check(&tree(&files))
    }

    const GOOD: [&str; 2] = [
        "../crates/a/OPTIMIZATIONS.md",
        "../bindings/py/OPTIMIZATIONS.md",
    ];

    /// Every package ships its guide: a package without one is named, its
    /// documented neighbour and a manifest-free directory are not.
    #[test]
    fn a_package_without_a_guide_is_named() {
        assert_eq!(with_summary(&table(&GOOD)), Vec::<String>::new());
        let files = [
            ("crates/a/Cargo.toml", ""),
            ("crates/a/OPTIMIZATIONS.md", ""),
            ("crates/b/Cargo.toml", ""),
            ("bindings/py/pyproject.toml", ""),
            (
                "docs/HOW_TO_OPTIMIZE.md",
                &table(&["../crates/a/OPTIMIZATIONS.md"]),
            ),
        ];
        let problems = check(&tree(&files));
        assert!(problems.iter().any(|p| p.starts_with("crates/b has no")));
        assert!(problems.iter().any(|p| p.starts_with("bindings/py has no")));
        assert!(!problems.iter().any(|p| p.starts_with("crates/a ")));
    }

    /// The table has exactly one row per package: a package with a guide and
    /// no row, and a package listed twice, each fail; the single-row neighbour
    /// passes.
    #[test]
    fn a_package_needs_exactly_one_table_row() {
        let missing = with_summary(&table(&GOOD[..1]));
        assert_eq!(missing.len(), 1, "{missing:?}");
        assert!(
            missing[0].contains("bindings/py/OPTIMIZATIONS.md") && missing[0].contains("0 rows")
        );
        let twice = with_summary(&table(&[GOOD[0], GOOD[1], GOOD[0]]));
        assert_eq!(twice.len(), 1, "{twice:?}");
        assert!(twice[0].contains("crates/a/OPTIMIZATIONS.md") && twice[0].contains("2 rows"));
    }

    /// A row must link its package's own guide: a dead link, a misspelled file
    /// name, another file and a row without a link each fail, with the valid
    /// rows beside them still accepted.
    #[test]
    fn a_row_must_link_a_packages_own_guide() {
        for bad in [
            "../crates/c/OPTIMIZATIONS.md#x",
            "../crates/a/OPTIMIZATION.md",
            "../crates/a/README.md",
        ] {
            let problems = with_summary(&table(&[GOOD[0], GOOD[1], bad]));
            assert_eq!(problems.len(), 1, "{bad}: {problems:?}");
            assert!(problems[0].contains("not a package's own"), "{problems:?}");
        }
        let unlinked = format!("{}| `q` | none | x |\n", table(&GOOD));
        let problems = with_summary(&unlinked);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("no link"));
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
