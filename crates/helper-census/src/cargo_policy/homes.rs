// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Native homes: whether `crate::module::item` names first-party code.
//!
//! The first segment is a workspace library's crate name; each further
//! segment is an out-of-line `mod` followed to its file, and the last names an
//! item the module defines or re-exports, an item a column-0 macro invocation
//! generates, a `#[macro_export]` macro at the crate root, or a member that an
//! `impl` of the previous item declares. Comments are removed first, so a name
//! mentioned only in prose never counts.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use purrdf_regex::{Regex, RegexBuilder};

use super::evidence::Error;

const MODULE_FILES: [&str; 3] = ["lib.rs", "main.rs", "mod.rs"];

fn identifier(segment: &str) -> bool {
    !segment.is_empty()
        && segment.bytes().enumerate().all(|(index, byte)| {
            byte == b'_' || byte.is_ascii_alphabetic() || (index > 0 && byte.is_ascii_digit())
        })
}

/// Whether `path` is a `::`-separated Rust path of plain identifiers.
pub(super) fn is_rust_path(path: &str) -> bool {
    path.split("::").all(identifier)
}

/// `text` with line comments and (nested) block comments removed and string
/// and raw string literals emptied, so neither a comment marker inside a
/// literal nor an item spelled in one is taken for code.
fn rust_code(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut code = String::with_capacity(text.len());
    let mut at = 0;
    let mut copied = 0;
    while at < bytes.len() {
        match (bytes[at], bytes.get(at + 1).copied()) {
            (b'/', Some(b'/')) => {
                code.push_str(&text[copied..at]);
                while at < bytes.len() && bytes[at] != b'\n' {
                    at += 1;
                }
                copied = at;
            }
            (b'/', Some(b'*')) => {
                code.push_str(&text[copied..at]);
                let mut depth = 0_usize;
                while at < bytes.len() {
                    match (bytes[at], bytes.get(at + 1).copied()) {
                        (b'/', Some(b'*')) => {
                            depth += 1;
                            at += 2;
                        }
                        (b'*', Some(b'/')) => {
                            depth -= 1;
                            at += 2;
                            if depth == 0 {
                                break;
                            }
                        }
                        (b'\n', _) => {
                            code.push('\n');
                            at += 1;
                        }
                        _ => at += 1,
                    }
                }
                copied = at;
            }
            (b'"', _) => {
                code.push_str(&text[copied..at]);
                code.push_str("\"\"");
                at = skip_string(bytes, at);
                copied = at;
            }
            (b'r', Some(b'"' | b'#')) if at == 0 || !is_word(bytes[at - 1]) => {
                let end = skip_raw_string(bytes, at);
                if end > at + 1 {
                    code.push_str(&text[copied..at]);
                    code.push_str("\"\"");
                    copied = end;
                }
                at = end;
            }
            (b'\'', _) => at = skip_character(bytes, at),
            _ => at += 1,
        }
    }
    code.push_str(&text[copied..]);
    code
}

const fn is_word(byte: u8) -> bool {
    byte == b'_' || byte.is_ascii_alphanumeric()
}

/// The index after the string literal opening at `at`.
fn skip_string(bytes: &[u8], at: usize) -> usize {
    let mut index = at + 1;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index += 2,
            b'"' => return index + 1,
            _ => index += 1,
        }
    }
    bytes.len()
}

/// The index after the raw string literal whose `r` is at `at`; `at + 1`
/// when the `r` does not open one.
fn skip_raw_string(bytes: &[u8], at: usize) -> usize {
    let hashes = bytes[at + 1..]
        .iter()
        .take_while(|&&byte| byte == b'#')
        .count();
    if bytes.get(at + 1 + hashes) != Some(&b'"') {
        return at + 1;
    }
    let mut closing = vec![b'"'];
    closing.extend(std::iter::repeat_n(b'#', hashes));
    let body = at + 2 + hashes;
    bytes[body..]
        .windows(closing.len())
        .position(|window| window == closing.as_slice())
        .map_or(bytes.len(), |end| body + end + closing.len())
}

/// The index after the character literal opening at `at`; `at + 1` for a
/// lifetime, which has no closing quote.
fn skip_character(bytes: &[u8], at: usize) -> usize {
    match (bytes.get(at + 1), bytes.get(at + 2), bytes.get(at + 3)) {
        (Some(b'\\'), _, _) => bytes[at + 2..]
            .iter()
            .position(|&byte| byte == b'\'')
            .map_or(at + 1, |end| at + 2 + end + 1),
        (Some(_), Some(b'\''), _) => at + 3,
        _ => at + 1,
    }
}

fn pattern(source: &str, multi_line: bool, dot_all: bool) -> Result<Regex, Error> {
    RegexBuilder::new(source)
        .multi_line(multi_line)
        .dot_matches_new_line(dot_all)
        .build()
        .map_err(|cause| Error::Invariant(format!("native-home pattern {source}: {cause}")))
}

/// The resolver over a set of library roots, reading each file once.
pub(super) struct Homes<'a> {
    lib_roots: &'a BTreeMap<String, BTreeSet<PathBuf>>,
    code: BTreeMap<PathBuf, Option<String>>,
    crates: BTreeMap<PathBuf, Vec<PathBuf>>,
    item_macro: Regex,
}

impl<'a> Homes<'a> {
    /// A resolver over library crate name -> `src/lib.rs` roots.
    pub(super) fn new(lib_roots: &'a BTreeMap<String, BTreeSet<PathBuf>>) -> Result<Self, Error> {
        Ok(Self {
            lib_roots,
            code: BTreeMap::new(),
            crates: BTreeMap::new(),
            item_macro: pattern(r"^[A-Za-z_][A-Za-z0-9_]*!\s*([({\[])", true, false)?,
        })
    }

    /// The comment-free code of `file`, or `None` when it is not a file.
    fn code(&mut self, file: &Path) -> Result<Option<&str>, Error> {
        if !self.code.contains_key(file) {
            let code = if file.is_file() {
                let text = std::fs::read_to_string(file).map_err(|cause| Error::Read {
                    path: file.to_owned(),
                    cause,
                })?;
                Some(rust_code(&text))
            } else {
                None
            };
            self.code.insert(file.to_owned(), code);
        }
        Ok(self.code.get(file).and_then(Option::as_deref))
    }

    /// Every `.rs` file under `crate_dir`, sorted.
    fn crate_files(&mut self, crate_dir: &Path) -> Result<Vec<PathBuf>, Error> {
        if let Some(files) = self.crates.get(crate_dir) {
            return Ok(files.clone());
        }
        let mut files = Vec::new();
        let mut pending = vec![crate_dir.to_owned()];
        while let Some(directory) = pending.pop() {
            let entries = std::fs::read_dir(&directory).map_err(|cause| Error::Read {
                path: directory.clone(),
                cause,
            })?;
            for entry in entries {
                let path = entry
                    .map_err(|cause| Error::Read {
                        path: directory.clone(),
                        cause,
                    })?
                    .path();
                if path.is_dir() {
                    pending.push(path);
                } else if path.is_file()
                    && path.extension().is_some_and(|extension| extension == "rs")
                {
                    files.push(path);
                }
            }
        }
        files.sort();
        self.crates.insert(crate_dir.to_owned(), files.clone());
        Ok(files)
    }

    fn any_file(&mut self, crate_dir: &Path, test: impl Fn(&str) -> bool) -> Result<bool, Error> {
        for file in self.crate_files(crate_dir)? {
            if self.code(&file)?.is_some_and(&test) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// A column-0 macro invocation in `code` names `name` among its
    /// arguments, as `hasher!(FixedHasher, …)` generates `FixedHasher`.
    fn item_macro_generates(&self, code: &str, name: &Regex) -> bool {
        for invocation in self.item_macro.captures_iter(code) {
            let Some(opener) = invocation.get(1) else {
                continue;
            };
            let open = opener.as_str().chars().next().unwrap_or('(');
            let close = match open {
                '(' => ')',
                '{' => '}',
                _ => ']',
            };
            let start = opener.end();
            let mut depth = 1_usize;
            for (offset, character) in code[start..].char_indices() {
                if character == open {
                    depth += 1;
                } else if character == close {
                    depth -= 1;
                    if depth == 0 {
                        if name.is_match(&code[start..start + offset]) {
                            return true;
                        }
                        break;
                    }
                }
            }
        }
        false
    }

    /// Whether `rest` resolves in the module whose source is `file`.
    fn module_resolves(
        &mut self,
        file: &Path,
        rest: &[&str],
        crate_dir: &Path,
        at_root: bool,
    ) -> Result<bool, Error> {
        let Some(code) = self.code(file)?.map(str::to_owned) else {
            return Ok(false);
        };
        let Some((head, tail)) = rest.split_first() else {
            return Ok(true);
        };
        let declares_module = pattern(
            &format!(r"^\s*(?:pub(?:\s*\([^)]*\))?\s+)?mod\s+{head}\s*;"),
            true,
            false,
        )?;
        if declares_module.is_match(&code) {
            let stem_dir = file.with_extension("");
            let module_file = file
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| MODULE_FILES.contains(&name));
            let directory = if module_file {
                file.parent().map_or_else(PathBuf::new, Path::to_owned)
            } else {
                stem_dir
            };
            for candidate in [
                directory.join(format!("{head}.rs")),
                directory.join(head).join("mod.rs"),
            ] {
                if candidate.is_file() {
                    return self.module_resolves(&candidate, tail, crate_dir, false);
                }
            }
            return Ok(false);
        }
        let definition = pattern(
            &format!(
                r"\b(?:fn|struct|enum|union|trait|type|const|static|mod)\s+{head}\b|\bmacro_rules!\s*{head}\b"
            ),
            false,
            false,
        )?;
        let reexport = pattern(&format!(r"\buse\s[^;]*\b{head}\b[^;]*;"), false, false)?;
        let word = pattern(&format!(r"\b{head}\b"), false, false)?;
        let mut declared = definition.is_match(&code)
            || reexport.is_match(&code)
            || self.item_macro_generates(&code, &word);
        if !declared && at_root {
            let exported = pattern(
                &format!(r"#\[macro_export\][^!]*?\bmacro_rules!\s*{head}\b"),
                false,
                true,
            )?;
            declared = self.any_file(crate_dir, |code| exported.is_match(code))?;
        }
        match tail {
            [] => Ok(declared),
            [member] if declared => {
                let implementation = pattern(
                    &format!(r"\bimpl\b[^{{;]*\b{head}\b[^{{;]*\{{"),
                    false,
                    false,
                )?;
                let declares =
                    pattern(&format!(r"\b(?:fn|const|type)\s+{member}\b"), false, false)?;
                self.any_file(crate_dir, |code| {
                    implementation.is_match(code) && declares.is_match(code)
                })
            }
            _ => Ok(false),
        }
    }

    /// Whether `path` names first-party code.
    pub(super) fn resolves(&mut self, path: &str) -> Result<bool, Error> {
        if !is_rust_path(path) {
            return Ok(false);
        }
        let segments: Vec<&str> = path.split("::").collect();
        let roots: Vec<PathBuf> = self
            .lib_roots
            .get(segments[0])
            .into_iter()
            .flatten()
            .cloned()
            .collect();
        for root in roots {
            let crate_dir = root.parent().map_or_else(PathBuf::new, Path::to_owned);
            if self.module_resolves(&root, &segments[1..], &crate_dir, true)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// A fixture crate tree: every home that resolves, beside the nearest one
/// that must not.
pub(super) fn self_test_cases() -> Vec<(&'static str, bool)> {
    let Ok(directory) = purrdf_testkit::TempDir::for_unit_test() else {
        return vec![("homes: the fixture crate tree can be written", false)];
    };
    let src = directory.path().join("lex/src");
    let files = [
        (
            "lib.rs",
            "//! Mentions `mod json;` and `fn ghost` only in prose.\npub mod scan;\npub(crate) mod nested;\nmod json_escape;\npub mod bench;\npub use scan::find_byte as first_byte;\n/* outer /* inner */ fn commented_out() {} */\npub fn after_nested() {}\nconst OPEN: &str = \"/*\";\npub fn after_literal() {}\nconst HELP: &str = \"fn in_literal() {}\";\nconst RAW: &str = r#\"fn in_raw() {}\"#;\nhasher!(\n    /// A generated hasher.\n    FixedHasher,\n    Selected\n);\nfn body() {\n    println!(\"{}\", Phantom);\n}\n",
        ),
        (
            "bench.rs",
            "#[macro_export]\nmacro_rules! bench_group { () => {}; }\nmacro_rules! local_only { () => {}; }\n",
        ),
        (
            "scan.rs",
            "/// `fn find_bytes` is not declared here.\npub fn find_byte(haystack: &[u8], needle: u8) -> Option<usize> { None }\n",
        ),
        ("nested/mod.rs", "pub mod deeper;\n"),
        (
            "nested/deeper.rs",
            "pub struct Leaf;\nimpl Leaf {\n    pub fn grow(&self) {}\n}\n",
        ),
        ("json_escape.rs", "pub fn escape() {}\n"),
    ];
    let written = std::fs::create_dir_all(src.join("nested")).is_ok()
        && files
            .iter()
            .all(|(name, text)| std::fs::write(src.join(name), text).is_ok());
    let roots = BTreeMap::from([(
        "fixture_lex".to_owned(),
        BTreeSet::from([src.join("lib.rs")]),
    )]);
    let cases = [
        ("fixture_lex", true),
        ("fixture_lex::scan", true),
        ("fixture_lex::scan::find_byte", true),
        ("fixture_lex::first_byte", true),
        ("fixture_lex::nested::deeper::Leaf", true),
        ("fixture_lex::json_escape", true),
        ("fixture_lex::FixedHasher", true),
        ("fixture_lex::bench_group", true),
        ("fixture_lex::bench::local_only", true),
        ("fixture_lex::nested::deeper::Leaf::grow", true),
        ("fixture_lex::after_nested", true),
        ("fixture_lex::after_literal", true),
        ("fixture_lex::in_literal", false),
        ("fixture_lex::in_raw", false),
        ("fixture_lex::json", false),
        ("fixture_lex::scan::find_bytes", false),
        ("fixture_lex::ghost", false),
        ("fixture_lex::commented_out", false),
        ("fixture_lex::nested::Leaf", false),
        ("fixture_lex::Phantom", false),
        ("fixture_lex::local_only", false),
        ("fixture_lex::nested::deeper::Leaf::shrink", false),
        ("fixture_missing", false),
        ("fixture lex::scan", false),
    ];
    let held = written
        && Homes::new(&roots).is_ok_and(|mut homes| {
            cases
                .iter()
                .all(|(home, expected)| homes.resolves(home).is_ok_and(|found| found == *expected))
        });
    vec![(
        "homes: every fixture home resolves and every near miss does not",
        held,
    )]
}
