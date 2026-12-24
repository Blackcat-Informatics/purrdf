// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Report-only corpus surveys for scanner changes. Matches are inspection
//! candidates and carry no conformance verdict.

use crate::source::{Disk, Tree};
use purrdf_glob::{CompiledGlob, Mode};
use purrdf_lex::terminals::{is_unicode_white_space, is_ws_char};
use purrdf_regex::Regex;
use std::{collections::BTreeMap, path::Path, process::ExitCode};

const PATTERNS: [&str; 9] = [
    "vectors/**/*",
    "queries/**/*",
    "crates/**/tests/data/**/*",
    "crates/**/tests/fixtures/**/*",
    "crates/**/corpus/**/*",
    "docs/book/po/*.po",
    "docs/playground/examples/*",
    "bindings/python/tests/**/*",
    "crates/rdf-wasm/js/**/*",
];

fn position(before: &str) -> &'static str {
    let mut quote = None;
    let mut iri = false;
    let mut chars = before.chars();
    while let Some(ch) = chars.next() {
        if let Some(end) = quote {
            if ch == '\\' {
                chars.next();
            } else if ch == end {
                quote = None;
            }
        } else if iri {
            iri = ch != '>';
        } else {
            match ch {
                '"' | '\'' => quote = Some(ch),
                '<' => iri = true,
                '#' => return "comment",
                _ => {}
            }
        }
    }
    if quote.is_some() {
        "string-body"
    } else if iri {
        "iriref-body"
    } else {
        "BARE"
    }
}

struct Survey {
    patterns: Vec<CompiledGlob>,
    brackets: Regex,
    heads: Regex,
    refusals: bool,
    files: usize,
    counts: BTreeMap<String, usize>,
    locations: Vec<String>,
}

impl Survey {
    fn file(&mut self, path: &str, text: &str) {
        if self.refusals {
            if text.starts_with('\u{feff}') {
                *self.counts.entry("leading-bom".into()).or_default() += 1;
                self.locations.push(format!("{path}: leading-bom"));
            }
            for (name, pattern) in [
                ("comment-emptied-bracket", &self.brackets),
                ("head-class", &self.heads),
            ] {
                for capture in pattern.captures_iter(text) {
                    // Only the head test consumes a boundary character.
                    let found = capture
                        .get(1)
                        .unwrap_or_else(|| capture.get(0).expect("a match has group zero"));
                    let line = text[..found.start()]
                        .bytes()
                        .filter(|b| *b == b'\n')
                        .count()
                        + 1;
                    *self.counts.entry(name.into()).or_default() += 1;
                    self.locations
                        .push(format!("{path}:{line} {name} {:?}", found.as_str()));
                }
            }
        } else {
            // The text survey splits at Unicode line boundaries, including
            // vertical tab and form feed. CRLF counts as a single boundary.
            let lines = text.lines().flat_map(|line| {
                line.split([
                    '\r', '\u{b}', '\u{c}', '\u{1c}', '\u{1d}', '\u{1e}', '\u{85}', '\u{2028}',
                    '\u{2029}',
                ])
            });
            for (index, line) in lines.enumerate() {
                for (at, ch) in line.char_indices() {
                    if is_unicode_white_space(ch) && !is_ws_char(ch)
                        || matches!(
                            u32::from(ch),
                            0x200B | 0x200E | 0x200F | 0x2060 | 0xFEFF | 0xAD
                        )
                    {
                        let where_ = position(&line[..at]);
                        let code = u32::from(ch);
                        *self
                            .counts
                            .entry(format!("U+{code:04X} {where_}"))
                            .or_default() += 1;
                        if where_ == "BARE" {
                            self.locations
                                .push(format!("{path}:{} U+{code:04X}", index + 1));
                        }
                    }
                }
            }
        }
    }
    fn directory(&mut self, tree: &Disk, dir: &str) -> Result<(), String> {
        for (name, is_dir) in tree.optional_directory(dir).map_err(|e| e.to_string())? {
            let path = format!("{dir}/{name}");
            if is_dir {
                self.directory(tree, &path)?;
            } else if matches!(
                Path::new(&name).extension().and_then(|e| e.to_str()),
                Some(
                    "ttl"
                        | "trig"
                        | "nt"
                        | "nq"
                        | "rq"
                        | "ru"
                        | "srx"
                        | "srj"
                        | "shex"
                        | "smap"
                        | "shaclc"
                        | "json"
                        | "jsonld"
                        | "po"
                        | "py"
                        | "js"
                        | "ts"
                        | "md"
                )
            ) {
                for pattern in &self.patterns {
                    if pattern
                        .match_literal(&path, u64::MAX)
                        .map_err(|e| e.to_string())?
                        .matched
                    {
                        self.files += 1;
                        let bytes = std::fs::read(tree.root.join(&path))
                            .map_err(|e| format!("{path}: {e}"))?;
                        match std::str::from_utf8(&bytes) {
                            Ok(text) => self.file(&path, text),
                            Err(error) => eprintln!(
                                "{path}: binary vector excluded from text survey: {error}"
                            ),
                        }
                        break;
                    }
                }
            }
        }
        Ok(())
    }
}

pub(super) fn run(tree: &Disk, refusals: bool) -> Result<ExitCode, String> {
    let patterns = PATTERNS
        .iter()
        .map(|p| CompiledGlob::compile(p, Mode::Path).map_err(|e| e.to_string()))
        .collect::<Result<_, _>>()?;
    let mut survey = Survey {
        patterns,
        refusals,
        files: 0,
        counts: if refusals {
            ["comment-emptied-bracket", "leading-bom", "head-class"]
                .into_iter()
                .map(|key| (key.to_owned(), 0))
                .collect()
        } else {
            BTreeMap::new()
        },
        locations: Vec::new(),
        brackets: Regex::new(r"\[[ \t]*(?:#[^\n]*)?\n(?:\s*#[^\n]*\n)*\s*\]")
            .map_err(|e| e.to_string())?,
        heads: Regex::new(r"(?:^|[^\w:])((?:[a-zA-Z_][\w.-]*)?:[-.̀-ͯ·‿⁀])|_:[-.̀-ͯ·‿⁀]")
            .map_err(|e| e.to_string())?,
    };
    for root in [
        "vectors",
        "queries",
        "crates",
        "docs/book/po",
        "docs/playground/examples",
        "bindings/python/tests",
    ] {
        survey.directory(tree, root)?;
    }
    println!(
        "{} files over {} globs",
        survey.files,
        survey.patterns.len()
    );
    for (key, count) in survey.counts {
        println!("{key}: {count}");
    }
    for location in survey.locations {
        println!("{location}");
    }
    Ok(ExitCode::SUCCESS)
}
