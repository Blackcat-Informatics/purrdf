// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The error-inspection gate: every shipping type that implements
//! `std::error::Error` also implements `purrdf_hash::error::StructuredError`,
//! so a consumer records its variant and fields without rendering it.
//!
//! The scan reads shipping library, binary and build-script source reached
//! through `mod` declarations, as the rest of the census does. It matches an
//! error to its inspection by package and type name. A type counts as an error
//! when an `impl Error for T` block names it, or when `error_source!`,
//! `error_sources!` or `message_error!` declare it. The shared message macro
//! also implements inspection. The scan recognizes direct inspection impls
//! and item macros with an inspection impl in their expansion and an
//! unqualified invocation after their definition in the same source module.
//!
//! Development and host tooling packages ([`TOOLING`]) are outside the gate.
//!
//! `error-inspection-exempt.txt` lists the types that do not yet have an
//! implementation, one `package::Type` per line, with `#` comments. An entry
//! naming a type that is no longer an error, or that is inspected, fails the
//! gate, so the list only shrinks.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use proc_macro2::{TokenStream, TokenTree};

use crate::source::{Disk, Tree, Workspace};

/// The repository-relative exemption list.
const EXEMPT: &str = "error-inspection-exempt.txt";
/// Packages that are development and host tooling, not a shipped error
/// surface: their errors end at a command line or a test report.
const TOOLING: &[&str] = &[
    "helper-census",
    "wasm-link",
    "purrdf-testkit",
    "purrdf-alloc-probe",
    "purrdf-conformance-kit",
    "purrdf-bench",
    "purrdf-envelope-probe",
    "purrdf-sparql-conformance",
    "purrdf-shacl-conformance",
    "purrdf-hash-conformance",
];
/// Macros that declare an error type from their first path.
const DECLARING_MACROS: &[&str] = &["error_source", "error_sources"];
/// The macro that defines error structs and enums inside its invocation.
const DEFINING_MACRO: &str = "message_error";

/// Where an error type is declared.
#[derive(Debug, Clone)]
pub(crate) struct Site {
    /// The repository-relative file.
    file: String,
}

/// Error declarations and inspection implementations seen in shipping source.
#[derive(Debug, Default)]
pub(crate) struct Facts {
    /// Every error type, by `(package, type name)`, with each declaration.
    errors: BTreeMap<(String, String), Vec<Site>>,
    /// How many inspection implementations each `(package, type name)` has.
    inspected: BTreeMap<(String, String), usize>,
    /// The latest local definition of each macro, by package, module, file and name.
    inspector_macros: BTreeMap<(String, String, String, String), bool>,
}

impl Facts {
    /// Record an `impl` block.
    pub(crate) fn impl_block(&mut self, package: &str, file: &str, item: &syn::ItemImpl) {
        let Some((path, _)) = &item.trait_ else {
            return;
        };
        let Some(trait_name) = path.segments.last() else {
            return;
        };
        let syn::Type::Path(owner) = item.self_ty.as_ref() else {
            return;
        };
        let Some(owner) = owner.path.segments.last() else {
            return;
        };
        let key = (package.to_owned(), owner.ident.to_string());
        match trait_name.ident.to_string().as_str() {
            "Error" => self.declare(key, file),
            "StructuredError" => *self.inspected.entry(key).or_default() += 1,
            _ => {}
        }
    }

    /// Record an item macro: a definition or an invocation.
    pub(crate) fn macro_item(
        &mut self,
        package: &str,
        module: &str,
        file: &str,
        item: &syn::ItemMacro,
    ) {
        let Some(name) = item.mac.path.segments.last().map(|s| s.ident.to_string()) else {
            return;
        };
        let macro_key = |name| (package.to_owned(), module.to_owned(), file.to_owned(), name);
        if name == "macro_rules" {
            if let Some(defined) = &item.ident {
                self.inspector_macros.insert(
                    macro_key(defined.to_string()),
                    expands_inspection(&item.mac.tokens),
                );
            }
            return;
        }
        if DECLARING_MACROS.contains(&name.as_str()) {
            if let Some(owner) = leading_path_name(&item.mac.tokens) {
                self.declare((package.to_owned(), owner), file);
            }
        } else if name == DEFINING_MACRO {
            for owner in defined_types(&item.mac.tokens) {
                let key = (package.to_owned(), owner);
                self.declare(key.clone(), file);
                let path = &item.mac.path.segments;
                if path.len() == 2 && path[0].ident == "purrdf_lex" {
                    *self.inspected.entry(key).or_default() += 1;
                }
            }
        } else if item.mac.path.segments.len() == 1
            && self.inspector_macros.get(&macro_key(name)) == Some(&true)
        {
            let mut idents = BTreeSet::new();
            collect_idents(&item.mac.tokens, &mut idents);
            for ident in idents {
                *self
                    .inspected
                    .entry((package.to_owned(), ident))
                    .or_default() += 1;
            }
        }
    }

    fn declare(&mut self, key: (String, String), file: &str) {
        if TOOLING.contains(&key.0.as_str()) {
            return;
        }
        self.errors.entry(key).or_default().push(Site {
            file: file.to_owned(),
        });
    }

    /// How many inspection implementations `(package, name)` has.
    fn inspection_count(&self, package: &str, name: &str) -> usize {
        self.inspected
            .get(&(package.to_owned(), name.to_owned()))
            .copied()
            .unwrap_or(0)
    }
}

/// Find an item-level inspection impl inside a macro transcriber.
fn expands_inspection(tokens: &TokenStream) -> bool {
    let mut tokens = tokens.clone().into_iter();
    while let Some(token) = tokens.next() {
        if matches!(token, TokenTree::Punct(punct) if punct.as_char() == '=')
            && matches!(tokens.next(), Some(TokenTree::Punct(punct)) if punct.as_char() == '>')
            && let Some(TokenTree::Group(expansion)) = tokens.next()
            && inspection_impl(&expansion.stream())
        {
            return true;
        }
    }
    false
}

fn inspection_impl(tokens: &TokenStream) -> bool {
    let mut tokens = tokens.clone().into_iter();
    while let Some(token) = tokens.next() {
        if !matches!(token, TokenTree::Ident(ident) if ident == "impl") {
            continue;
        }
        let mut last = None;
        for token in tokens.by_ref() {
            match token {
                TokenTree::Ident(ident) if ident == "for" => {
                    if last.is_some_and(|last| last == "StructuredError") {
                        return true;
                    }
                    break;
                }
                TokenTree::Ident(ident) => last = Some(ident),
                TokenTree::Punct(punct) if punct.as_char() == ':' => {}
                _ => break,
            }
        }
    }
    false
}

fn collect_idents(tokens: &TokenStream, into: &mut BTreeSet<String>) {
    for tree in tokens.clone() {
        match tree {
            TokenTree::Ident(ident) => {
                into.insert(ident.to_string());
            }
            TokenTree::Group(group) => collect_idents(&group.stream(), into),
            _ => {}
        }
    }
}

/// The last identifier of the leading `a::b::C` path of `tokens`.
fn leading_path_name(tokens: &TokenStream) -> Option<String> {
    let mut last = None;
    let mut expecting_ident = true;
    let mut iterator = tokens.clone().into_iter().peekable();
    while let Some(tree) = iterator.next() {
        match tree {
            TokenTree::Ident(ident) if expecting_ident => {
                last = Some(ident.to_string());
                expecting_ident = false;
            }
            TokenTree::Punct(punct) if punct.as_char() == ':' && !expecting_ident => {
                // `::` is two joint colons; consume the second.
                if matches!(iterator.peek(), Some(TokenTree::Punct(next)) if next.as_char() == ':')
                {
                    iterator.next();
                }
                expecting_ident = true;
            }
            _ => break,
        }
    }
    last
}

/// The names following `struct` or `enum` at any depth of `tokens`.
fn defined_types(tokens: &TokenStream) -> Vec<String> {
    let mut found = Vec::new();
    let mut previous_declares = false;
    for tree in tokens.clone() {
        match tree {
            TokenTree::Ident(ident) => {
                if previous_declares {
                    found.push(ident.to_string());
                }
                previous_declares = ident == "struct" || ident == "enum";
            }
            TokenTree::Group(group) => {
                previous_declares = false;
                found.extend(defined_types(&group.stream()));
            }
            _ => previous_declares = false,
        }
    }
    found
}

/// The exemption entries of `tree`: `(package, type name)` with the line.
fn exemptions(tree: &dyn Tree, problems: &mut Vec<String>) -> Vec<((String, String), usize)> {
    let Some(text) = tree.read(EXEMPT) else {
        problems.push(format!("{EXEMPT} is missing"));
        return Vec::new();
    };
    let mut entries = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.split('#').next().unwrap_or_default().trim();
        if line.is_empty() {
            continue;
        }
        match line.split_once("::") {
            Some((package, name)) if !package.is_empty() && !name.is_empty() => {
                entries.push(((package.to_owned(), name.to_owned()), index + 1));
            }
            _ => problems.push(format!(
                "{EXEMPT}:{} entry `{line}` is not `package::Type`",
                index + 1
            )),
        }
    }
    entries
}

/// Every violation found in the walked `workspace`, in a stable order.
pub(crate) fn check(workspace: &Workspace, tree: &dyn Tree) -> Vec<String> {
    let facts = &workspace.errors_seen;
    let mut problems = Vec::new();
    let exempt = exemptions(tree, &mut problems);
    let exempt_keys: BTreeSet<&(String, String)> = exempt.iter().map(|(key, _)| key).collect();
    for ((package, name), sites) in &facts.errors {
        let missing = sites
            .len()
            .saturating_sub(facts.inspection_count(package, name));
        if missing > 0 && !exempt_keys.contains(&(package.clone(), name.clone())) {
            problems.push(format!(
                "{package}::{name} ({}) implements Error without StructuredError",
                sites[0].file
            ));
        }
    }
    for ((package, name), line) in &exempt {
        let key = (package.clone(), name.clone());
        let Some(sites) = facts.errors.get(&key) else {
            problems.push(format!(
                "{EXEMPT}:{line} exempts {package}::{name}, which is not a shipping error type"
            ));
            continue;
        };
        if sites.len() <= facts.inspection_count(package, name) {
            problems.push(format!(
                "{EXEMPT}:{line} exempts {package}::{name}, which is inspected; remove the entry"
            ));
        }
    }
    problems
}

/// Check the checkout at `root`; print the verdict and return the exit code.
pub(crate) fn run(root: &Path) -> Result<std::process::ExitCode, String> {
    let disk = Disk {
        root: root.to_path_buf(),
    };
    let workspace = Workspace::walk(&disk);
    if !workspace.errors.is_empty() {
        return Err(format!(
            "unparsable source:\n  {}",
            workspace.errors.join("\n  ")
        ));
    }
    let problems = check(&workspace, &disk);
    if problems.is_empty() {
        println!(
            "error inspection: every shipping error type implements StructuredError or is listed in {EXEMPT}"
        );
        return Ok(std::process::ExitCode::SUCCESS);
    }
    Err(format!(
        "{} problem(s):\n  {}\nImplement purrdf_hash::error::StructuredError for the type (error_visit!), or fix {EXEMPT}.",
        problems.len(),
        problems.join("\n  ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::Memory;

    fn tree(source: &str, exempt: &str) -> Memory {
        let mut tree = Memory::default();
        tree.files.insert(
            "crates/alpha/Cargo.toml".to_owned(),
            "[package]\nname = \"alpha\"\n".to_owned(),
        );
        tree.files
            .insert("crates/alpha/src/lib.rs".to_owned(), source.to_owned());
        tree.files.insert(EXEMPT.to_owned(), exempt.to_owned());
        tree
    }

    fn problems(source: &str, exempt: &str) -> Vec<String> {
        let tree = tree(source, exempt);
        check(&Workspace::walk(&tree), &tree)
    }

    const NONE: [String; 0] = [];

    const INSPECTED: &str = "pub struct Known;\nimpl std::error::Error for Known {}\nimpl purrdf_hash::error::StructuredError for Known {}\n";

    /// A plain error and a macro-declared error without inspection are refused,
    /// while the same shapes with an implementation pass.
    #[test]
    fn an_uninspected_error_is_refused_and_an_inspected_one_passes() {
        assert_eq!(problems(INSPECTED, ""), NONE);
        let plain = "pub struct Bare;\nimpl core::error::Error for Bare {}\n";
        assert_eq!(problems(plain, "").len(), 1);
        let declared = "pub enum Declared { A }\npurrdf_lex::error_source!(Declared { A });\n";
        assert_eq!(problems(declared, "").len(), 1);
        let defined = "message_error! { pub struct Told; }\n";
        assert_eq!(problems(defined, "").len(), 1);
        let shared = "purrdf_lex::message_error! { pub struct Told; }\n";
        assert_eq!(problems(shared, ""), NONE);
    }

    /// A macro-generated implementation counts for the types the invocation
    /// names, and only for those.
    #[test]
    fn an_inspector_macro_covers_the_types_it_is_invoked_for() {
        let covered = "macro_rules! inspect { ($t:ty) => { impl purrdf_hash::error::StructuredError for $t {} }; }\npub struct One;\nimpl std::error::Error for One {}\ninspect!(One);\n";
        assert_eq!(problems(covered, ""), NONE);
        let other = "macro_rules! inspect { ($t:ty) => { impl purrdf_hash::error::StructuredError for $t {} }; }\npub struct One;\nimpl std::error::Error for One {}\npub struct Two;\nimpl std::error::Error for Two {}\ninspect!(One);\n";
        assert_eq!(problems(other, "").len(), 1);
        let mention = "macro_rules! label { ($t:ty) => { stringify!(StructuredError) }; }\npub struct Bare;\nimpl std::error::Error for Bare {}\nlabel!(Bare);\n";
        assert_eq!(problems(mention, "").len(), 1);
    }

    /// A different macro bearing the same name does not cover a caller's error.
    #[test]
    fn macro_inspection_does_not_cross_module_or_package_definitions() {
        let source = "mod covered {
            macro_rules! inspect { ($t:ty) => { impl StructuredError for $t {} }; }
            pub struct One;
            impl std::error::Error for One {}
            inspect!(One);
        }
        mod uncovered {
            macro_rules! inspect { ($t:ty) => {} }
            pub struct Two;
            impl std::error::Error for Two {}
            inspect!(Two);
        }";
        let mut tree = tree(source, "");
        tree.files.insert(
            "crates/beta/Cargo.toml".to_owned(),
            "[package]\nname = \"beta\"\n".to_owned(),
        );
        tree.files.insert(
            "crates/beta/src/lib.rs".to_owned(),
            "macro_rules! inspect { ($t:ty) => {} }
            pub struct Three;
            impl std::error::Error for Three {}
            inspect!(Three);"
                .to_owned(),
        );
        let found = check(&Workspace::walk(&tree), &tree);
        assert_eq!(found.len(), 2);
        assert!(found[0].contains("alpha::Two"));
        assert!(found[1].contains("beta::Three"));
    }

    /// An exemption excuses an uninspected error; an entry that names an
    /// inspected type, a missing type or a malformed line is refused.
    #[test]
    fn exemptions_excuse_only_uninspected_errors() {
        let plain = "pub struct Bare;\nimpl core::error::Error for Bare {}\n";
        assert_eq!(problems(plain, "alpha::Bare # pending\n"), NONE);
        assert_eq!(problems(INSPECTED, "alpha::Known\n").len(), 1);
        assert_eq!(problems(plain, "alpha::Bare\nalpha::Ghost\n").len(), 1);
        assert_eq!(problems(plain, "alpha::Bare\nnonsense\n").len(), 1);
    }

    /// Tooling packages are outside the gate; the same source in a shipped
    /// package is refused.
    #[test]
    fn tooling_packages_are_not_gated() {
        let plain = "pub struct Bare;\nimpl core::error::Error for Bare {}\n";
        let mut tree = tree(plain, "");
        tree.files.insert(
            "crates/alpha/Cargo.toml".to_owned(),
            "[package]\nname = \"wasm-link\"\n".to_owned(),
        );
        assert_eq!(check(&Workspace::walk(&tree), &tree), NONE);
        assert_eq!(problems(plain, "").len(), 1);
    }

    /// Test-only code is not shipping source.
    #[test]
    fn test_only_errors_are_ignored() {
        let source = "#[cfg(test)]\nmod tests {\n    pub struct T;\n    impl std::error::Error for T {}\n}\n";
        assert_eq!(problems(source, ""), NONE);
    }

    /// A module file reached from the library root and a binary root of one package
    /// is one declaration: its error is covered by one inspection, not refused as
    /// declared twice.
    #[test]
    fn a_module_file_reached_from_two_roots_counts_once() {
        let mut tree = tree(
            "mod shared;\nimpl purrdf_hash::error::StructuredError for shared::Shared {}\n",
            "",
        );
        tree.files.insert(
            "crates/alpha/src/main.rs".to_owned(),
            "mod shared;\nfn main() {}\n".to_owned(),
        );
        tree.files.insert(
            "crates/alpha/src/shared.rs".to_owned(),
            "pub struct Shared;\nimpl std::error::Error for Shared {}\n".to_owned(),
        );
        assert_eq!(check(&Workspace::walk(&tree), &tree), NONE);
    }
}
