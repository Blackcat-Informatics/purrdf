// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The guide pages of The PurRDF Book.
//!
//! The usage guide, the optimization guide and every package's
//! `OPTIMIZATIONS.md` are the one place their text lives. `--write-book-guides`
//! renders each into `docs/book/src/guides/` (ignored by git) with its links
//! rewritten to resolve inside the book, and fails on a link it cannot
//! rewrite. [`check`] holds the repository to the same set: `SUMMARY.md` lists
//! exactly the pages the sources produce, and every Rust crate root links its
//! own page.

use std::collections::BTreeMap;
use std::path::{Component, Path};

use crate::crate_docs::packages;
use crate::source::{Disk, Tree};

/// Where the book is published.
const BOOK_URL: &str = "https://blackcat-informatics.github.io/purrdf/";
/// The forge address of a file at the integration branch.
const FORGE_FILE: &str = "https://github.com/Blackcat-Informatics/purrdf/blob/main/";
/// The forge address of a directory at the integration branch.
const FORGE_DIRECTORY: &str = "https://github.com/Blackcat-Informatics/purrdf/tree/main/";
/// The book sources.
const BOOK_SRC: &str = "docs/book/src/";
/// The book's table of contents.
const SUMMARY: &str = "docs/book/src/SUMMARY.md";
/// The generated pages, relative to [`BOOK_SRC`].
const GUIDES: &str = "guides/";
/// The per-package guide.
const GUIDE: &str = "OPTIMIZATIONS.md";
/// The two repository-wide guides: source, then page.
const WIDE: [(&str, &str); 2] = [
    ("docs/USING_PURRDF_FOR_FUN_AND_PROFIT.md", "guides/usage.md"),
    ("docs/HOW_TO_OPTIMIZE.md", "guides/optimization.md"),
];

/// One generated page.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Page {
    /// The repository-relative source.
    source: String,
    /// The page, relative to the book source directory.
    page: String,
}

/// Every page the checkout produces: the two guides, then each package's guide.
fn pages(tree: &dyn Tree) -> Result<Vec<Page>, String> {
    let wide = WIDE.iter().map(|(source, page)| Page {
        source: (*source).to_owned(),
        page: (*page).to_owned(),
    });
    let per_package = packages(tree)?.into_iter().map(|directory| Page {
        source: format!("{directory}/{GUIDE}"),
        page: package_page(&directory),
    });
    Ok(wide.chain(per_package).collect())
}

/// The page of the package at `directory` (`crates/lex`).
fn package_page(directory: &str) -> String {
    format!("{GUIDES}{directory}.md")
}

/// Write every page under `root`, replacing the previous output.
pub(crate) fn run(root: &Path) -> Result<std::process::ExitCode, String> {
    let rendered = render(&Disk {
        root: root.to_path_buf(),
    })?;
    let out = root.join(BOOK_SRC).join(GUIDES);
    if out.exists() {
        std::fs::remove_dir_all(&out).map_err(|error| format!("{}: {error}", out.display()))?;
    }
    for (page, text) in &rendered {
        let path = root.join(BOOK_SRC).join(page);
        let parent = path.parent().unwrap_or(&out);
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("{}: {error}", parent.display()))?;
        std::fs::write(&path, text).map_err(|error| format!("{}: {error}", path.display()))?;
    }
    println!(
        "book guides: wrote {} pages under {BOOK_SRC}{GUIDES}",
        rendered.len()
    );
    Ok(std::process::ExitCode::SUCCESS)
}

/// The text of every page by page path, or every link that cannot be rewritten.
fn render(tree: &dyn Tree) -> Result<BTreeMap<String, String>, String> {
    let pages = pages(tree)?;
    let by_source: BTreeMap<&str, &str> = pages
        .iter()
        .map(|page| (page.source.as_str(), page.page.as_str()))
        .collect();
    let mut rendered = BTreeMap::new();
    let mut problems = Vec::new();
    for page in &pages {
        let text = tree.read(&page.source).map_err(|e| e.to_string())?;
        let context = Context {
            tree,
            by_source: &by_source,
            source: &page.source,
            page: &page.page,
            own_anchors: anchors(&text),
        };
        match rewrite(&text, &context) {
            Ok(mut body) => {
                if !body.ends_with('\n') {
                    body.push('\n');
                }
                let source = &page.source;
                let footer = format!(
                    "\n---\n\n*This page is generated from [`{source}`]({FORGE_FILE}{source}). \
                     Edit that file; the book build regenerates the page.*\n"
                );
                body.push_str(&footer);
                rendered.insert(page.page.clone(), body);
            }
            Err(errors) => problems.extend(errors),
        }
    }
    if problems.is_empty() {
        Ok(rendered)
    } else {
        Err(format!(
            "{} problem(s):\n  {}",
            problems.len(),
            problems.join("\n  ")
        ))
    }
}

/// What rewriting one page needs to know.
struct Context<'a> {
    tree: &'a dyn Tree,
    /// Every source that has a page, to its page.
    by_source: &'a BTreeMap<&'a str, &'a str>,
    /// The source being rewritten.
    source: &'a str,
    /// Its page.
    page: &'a str,
    /// The heading anchors of the source.
    own_anchors: Vec<String>,
}

/// `text` with every link target rewritten to resolve in the book, or each
/// target that cannot be.
fn rewrite(text: &str, context: &Context<'_>) -> Result<String, Vec<String>> {
    let mut out = String::with_capacity(text.len() + 256);
    let mut errors = Vec::new();
    let mut fence: Option<(u8, usize)> = None;
    for (number, line) in text.lines().enumerate() {
        let mut fail = |message: String| {
            errors.push(format!("{}:{}: {message}", context.source, number + 1));
        };
        if let Some(opened) = fence_of(line) {
            match fence {
                None => fence = Some(opened),
                Some((mark, length)) if opened.0 == mark && opened.1 >= length => fence = None,
                Some(_) => {}
            }
            out.push_str(line);
        } else if fence.is_some() {
            out.push_str(line);
        } else {
            out.push_str(&rewrite_line(line, context, &mut fail));
        }
        out.push('\n');
    }
    if errors.is_empty() {
        Ok(out)
    } else {
        Err(errors)
    }
}

/// The fence character and length when `line` opens or closes a fenced block.
fn fence_of(line: &str) -> Option<(u8, usize)> {
    let trimmed = line.trim_start();
    if line.len() - trimmed.len() > 3 {
        return None;
    }
    let mark = *trimmed
        .as_bytes()
        .first()
        .filter(|b| matches!(b, b'`' | b'~'))?;
    let length = trimmed.bytes().take_while(|b| *b == mark).count();
    (length >= 3).then_some((mark, length))
}

/// One prose line with its link destinations rewritten.
fn rewrite_line(line: &str, context: &Context<'_>, fail: &mut dyn FnMut(String)) -> String {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len() + 64);
    let mut copied = 0;
    let mut i = 0;
    if let Some((start, end)) = definition_destination(line) {
        out.push_str(&line[..start]);
        out.push_str(&destination(&line[start..end], context, fail));
        out.push_str(&line[end..]);
        return out;
    }
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'`' => {
                let run = bytes[i..].iter().take_while(|b| **b == b'`').count();
                i = code_span_end(bytes, i + run, run).unwrap_or(i + run);
            }
            b'<' => {
                let rest = line[i..].to_ascii_lowercase();
                if rest.starts_with("<a ") || rest.starts_with("<img ") {
                    fail("raw HTML link or image; use Markdown link syntax".to_owned());
                }
                i += 1;
            }
            b']' if bytes.get(i + 1) == Some(&b'(') => {
                let (start, end) = inline_destination(line, i + 2);
                out.push_str(&line[copied..start]);
                out.push_str(&destination(&line[start..end], context, fail));
                copied = end;
                i = end;
            }
            _ => i += 1,
        }
    }
    out.push_str(&line[copied.min(line.len())..]);
    out
}

/// The index after the closing backtick run of `length` backticks, searching
/// from `from`.
fn code_span_end(bytes: &[u8], from: usize, length: usize) -> Option<usize> {
    let mut i = from;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let run = bytes[i..].iter().take_while(|b| **b == b'`').count();
            if run == length {
                return Some(i + run);
            }
            i += run;
        } else {
            i += 1;
        }
    }
    None
}

/// The byte range of the destination of the inline link whose parenthesis
/// opens just before `from`.
fn inline_destination(line: &str, from: usize) -> (usize, usize) {
    let bytes = line.as_bytes();
    let mut start = from;
    while bytes.get(start) == Some(&b' ') {
        start += 1;
    }
    if bytes.get(start) == Some(&b'<') {
        let end = line[start..].find('>').map_or(line.len(), |at| start + at);
        return (start + 1, end);
    }
    let mut depth = 0usize;
    let mut end = start;
    while let Some(&byte) = bytes.get(end) {
        match byte {
            b'(' => depth += 1,
            b')' if depth == 0 => break,
            b')' => depth -= 1,
            b' ' | b'\t' => break,
            _ => {}
        }
        end += 1;
    }
    (start, end)
}

/// The destination range of a reference definition line (`[label]: target`).
fn definition_destination(line: &str) -> Option<(usize, usize)> {
    let trimmed = line.trim_start();
    if line.len() - trimmed.len() > 3 || !trimmed.starts_with('[') {
        return None;
    }
    let label_end = trimmed.find("]:")?;
    let after = &trimmed[label_end + 2..];
    let skipped = after.len() - after.trim_start().len();
    let start = line.len() - after.len() + skipped;
    let length = line[start..]
        .find(char::is_whitespace)
        .unwrap_or(line.len() - start);
    Some((start, start + length))
}

/// The rewritten form of the destination `target`.
fn destination(target: &str, context: &Context<'_>, fail: &mut dyn FnMut(String)) -> String {
    match resolve(target, context) {
        Ok(rewritten) => rewritten,
        Err(message) => {
            fail(format!("link `{target}`: {message}"));
            target.to_owned()
        }
    }
}

/// Whether `target` starts with a URI scheme.
fn has_scheme(target: &str) -> bool {
    let Some((scheme, _)) = target.split_once(':') else {
        return false;
    };
    scheme
        .chars()
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
}

/// The book address of `target`, as written in the source at `context.source`.
fn resolve(target: &str, context: &Context<'_>) -> Result<String, String> {
    if target.is_empty() {
        return Err("empty destination".to_owned());
    }
    if let Some(anchor) = target.strip_prefix('#') {
        return if context.own_anchors.iter().any(|a| a == anchor) {
            Ok(target.to_owned())
        } else {
            Err("no heading in the page has this anchor".to_owned())
        };
    }
    if has_scheme(target) {
        return Ok(target.to_owned());
    }
    let (path, fragment) = target.split_once('#').map_or((target, ""), |(p, f)| (p, f));
    if path.contains('?') {
        return Err("a query string cannot be rewritten".to_owned());
    }
    if path.starts_with('/') {
        return Err("an absolute path cannot be rewritten".to_owned());
    }
    let directory = context.source.rsplit_once('/').map_or("", |(d, _)| d);
    let resolved = normalize(directory, path)?;
    let suffix = if fragment.is_empty() {
        String::new()
    } else {
        format!("#{fragment}")
    };
    if let Some(page) = context.by_source.get(resolved.as_str()) {
        if !fragment.is_empty() {
            let text = context.tree.read(&resolved).map_err(|e| e.to_string())?;
            if !anchors(&text).iter().any(|a| a == fragment) {
                return Err(format!(
                    "{resolved} has no heading with anchor `{fragment}`"
                ));
            }
        }
        return Ok(format!("{}{suffix}", relative(context.page, page)));
    }
    let Some(is_directory) = entry(context.tree, &resolved)? else {
        return Err(format!("{resolved} does not exist"));
    };
    if let Some(inside) = resolved.strip_prefix(BOOK_SRC) {
        return Ok(format!("{}{suffix}", relative(context.page, inside)));
    }
    let base = if is_directory {
        FORGE_DIRECTORY
    } else {
        FORGE_FILE
    };
    Ok(format!("{base}{resolved}{suffix}"))
}

/// `path` joined to `directory`, both repository-relative, as a clean
/// repository path.
fn normalize(directory: &str, path: &str) -> Result<String, String> {
    let mut joined = std::path::PathBuf::new();
    for component in Path::new(directory).join(path).components() {
        match component {
            Component::Normal(part) => joined.push(part),
            Component::ParentDir if joined.pop() => {}
            Component::ParentDir => return Err("leaves the repository".to_owned()),
            _ => {}
        }
    }
    joined
        .to_str()
        .map(str::to_owned)
        .ok_or_else(|| "is not UTF-8".to_owned())
}

/// Whether `path` exists in `tree`, and whether it is a directory.
fn entry(tree: &dyn Tree, path: &str) -> Result<Option<bool>, String> {
    let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
    Ok(tree
        .list(parent)
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|(entry, _)| entry == name)
        .map(|(_, is_directory)| is_directory))
}

/// The path from the directory of `from` to `to`, both relative to the book
/// source directory.
fn relative(from: &str, to: &str) -> String {
    let from: Vec<&str> = from.split('/').collect();
    let to: Vec<&str> = to.split('/').collect();
    let from = &from[..from.len() - 1];
    let common = from
        .iter()
        .zip(&to[..to.len() - 1])
        .take_while(|(a, b)| a == b)
        .count();
    let mut parts = vec![".."; from.len() - common];
    parts.extend(&to[common..]);
    parts.join("/")
}

/// The heading anchors of `text`, as mdBook assigns them: the heading
/// lowercased, whitespace to `-`, everything but alphanumerics, `-` and `_`
/// dropped, and a repeated anchor numbered.
fn anchors(text: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let mut fence: Option<(u8, usize)> = None;
    for line in text.lines() {
        if let Some(opened) = fence_of(line) {
            match fence {
                None => fence = Some(opened),
                Some((mark, length)) if opened.0 == mark && opened.1 >= length => fence = None,
                Some(_) => {}
            }
            continue;
        }
        if fence.is_some() || !line.starts_with('#') {
            continue;
        }
        let level = line.bytes().take_while(|b| *b == b'#').count();
        let Some(title) = line[level..].strip_prefix(' ').filter(|_| level <= 6) else {
            continue;
        };
        let base: String = title
            .trim()
            .trim_end_matches('#')
            .trim_end()
            .to_lowercase()
            .chars()
            .filter_map(|c| match c {
                c if c.is_alphanumeric() || matches!(c, '-' | '_') => Some(c),
                c if c.is_whitespace() => Some('-'),
                _ => None,
            })
            .collect();
        let repeats = found
            .iter()
            .filter(|anchor| {
                **anchor == base
                    || anchor
                        .strip_prefix(&format!("{base}-"))
                        .is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit()))
            })
            .count();
        found.push(if repeats == 0 {
            base
        } else {
            format!("{base}-{repeats}")
        });
    }
    found
}

/// Every violation of the book contract in `tree`: the pages render (a dry
/// run of generation), `SUMMARY.md` lists exactly the generated pages, and each
/// Rust crate root links its own page.
pub(crate) fn check(tree: &dyn Tree) -> Vec<String> {
    let mut problems = Vec::new();
    if let Err(error) = render(tree) {
        problems.push(format!("the guide pages do not render: {error}"));
    }
    let pages = match pages(tree) {
        Ok(pages) => pages,
        Err(error) => return vec![error],
    };
    match tree.read(SUMMARY) {
        Err(error) => problems.push(error.to_string()),
        Ok(summary) => {
            let listed = listed_pages(&summary);
            for page in &pages {
                let count = listed.iter().filter(|l| **l == page.page).count();
                if count != 1 {
                    problems.push(format!(
                        "{SUMMARY} lists {} {count} times; it needs exactly one entry for the \
                         page generated from {}",
                        page.page, page.source
                    ));
                }
            }
            for listed in listed {
                if !pages.iter().any(|page| page.page == listed) {
                    problems.push(format!(
                        "{SUMMARY} lists {listed}, which no guide or package produces"
                    ));
                }
            }
        }
    }
    for directory in pages
        .iter()
        .filter_map(|page| page.source.strip_suffix(&format!("/{GUIDE}")))
    {
        let mut found = None;
        for name in ["lib.rs", "main.rs"] {
            let root = format!("{directory}/src/{name}");
            match tree.optional(&root) {
                Ok(Some(text)) => {
                    found = Some((root, text));
                    break;
                }
                Ok(None) => {}
                Err(error) => problems.push(error.to_string()),
            }
        }
        let Some((root, text)) = found else { continue };
        let wanted = rustdoc_line(directory);
        if !text.lines().any(|line| line == wanted) {
            problems.push(format!("{root} does not carry the line `{wanted}`"));
        }
    }
    problems
}

/// The crate-root documentation line that links the book page of the package at
/// `directory`.
pub(crate) fn rustdoc_line(directory: &str) -> String {
    let page = package_page(directory).replace(".md", ".html");
    format!("//! Optimization guide: <{BOOK_URL}{page}>")
}

/// The `guides/` pages `SUMMARY.md` links, in order.
fn listed_pages(summary: &str) -> Vec<String> {
    summary
        .split("](")
        .skip(1)
        .filter_map(|rest| rest.split_once(')').map(|(target, _)| target))
        .filter(|target| target.starts_with(GUIDES))
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{check, render, rustdoc_line};
    use crate::source::Memory;

    fn tree(files: &[(&str, &str)]) -> Memory {
        Memory {
            files: files
                .iter()
                .map(|(path, text)| ((*path).to_owned(), (*text).to_owned()))
                .collect(),
        }
    }

    const USAGE: &str = "docs/USING_PURRDF_FOR_FUN_AND_PROFIT.md";
    const OPTIMIZE: &str = "docs/HOW_TO_OPTIMIZE.md";

    fn base<'a>(usage: &'a str, optimize: &'a str, crate_page: &'a str) -> Vec<(&'a str, &'a str)> {
        vec![
            (USAGE, usage),
            (OPTIMIZE, optimize),
            ("crates/a/Cargo.toml", ""),
            ("crates/a/OPTIMIZATIONS.md", crate_page),
            ("crates/a/README.md", ""),
            ("crates/a/SPEC.md", ""),
            ("docs/BENCHMARKS.md", ""),
        ]
    }

    fn rendered(files: &[(&str, &str)], page: &str) -> String {
        render(&tree(files)).expect("links rewrite")[page].clone()
    }

    /// Links resolve in the book: guide to guide, guide to crate page, crate
    /// page to its README on the forge, crate page to a sibling page; anchors
    /// survive; external links, code spans and fenced blocks are untouched.
    #[test]
    fn links_are_rewritten_to_resolve_in_the_book() {
        let usage = "# Use\n\n[opt](HOW_TO_OPTIMIZE.md#the-table) [a](../crates/a/OPTIMIZATIONS.md) \
                     `[x](nowhere.md)` [web](https://example.org/x)\n\n```\n[y](nowhere.md)\n```\n";
        let files = base(
            usage,
            "# Opt\n\n## The table\n",
            "# A\n\n[r](README.md) [s](./SPEC.md#x) [b](../../docs/BENCHMARKS.md)\n",
        );
        let text = rendered(&files, "guides/usage.md");
        assert!(text.contains("[opt](optimization.md#the-table)"), "{text}");
        assert!(text.contains("[a](crates/a.md)"), "{text}");
        assert!(text.contains("`[x](nowhere.md)`") && text.contains("[y](nowhere.md)"));
        assert!(text.contains("(https://example.org/x)"));
        let crate_page = rendered(&files, "guides/crates/a.md");
        assert!(crate_page.contains(
            "(https://github.com/Blackcat-Informatics/purrdf/blob/main/crates/a/README.md)"
        ));
        assert!(crate_page.contains("blob/main/crates/a/SPEC.md#x"));
        assert!(crate_page.contains("blob/main/docs/BENCHMARKS.md"));
    }

    /// A link that cannot be rewritten fails generation: a missing file, a
    /// missing anchor, an escape from the repository, an absolute path, a query
    /// and raw HTML each fail; the same page with valid neighbours renders.
    #[test]
    fn a_link_that_cannot_be_rewritten_fails_generation() {
        let valid = "[ok](README.md) [anchor](#a-heading) <https://example.org/>\n\n\
                     [d]: README.md\n\n## A heading\n";
        assert!(render(&tree(&base("# U\n", "# O\n", valid))).is_ok());
        for bad in [
            "[x]()",
            "[x](missing.md)",
            "[x](#no-such-heading)",
            "[x](../../../../outside.md)",
            "[x](/abs.md)",
            "[x](README.md?raw=1)",
            "[x](../../docs/HOW_TO_OPTIMIZE.md#no-such-heading)",
            "<a href=\"README.md\">x</a>",
            "[x]: missing.md",
        ] {
            let page = format!("{valid}\n{bad}\n");
            let error = render(&tree(&base("# U\n", "# O\n", &page))).expect_err(bad);
            assert!(
                error.contains("crates/a/OPTIMIZATIONS.md:"),
                "{bad}: {error}"
            );
        }
    }

    const SUMMARY_PATH: &str = "docs/book/src/SUMMARY.md";

    fn summary(entries: &[&str]) -> String {
        entries.iter().fold(String::new(), |mut text, page| {
            text.extend(["- [t](", page, ")\n"]);
            text
        })
    }

    fn with_summary(entries: &[&str]) -> Vec<String> {
        let line = rustdoc_line("crates/a");
        let summary = summary(entries);
        let mut files = base("", "", "");
        files.push((SUMMARY_PATH, &summary));
        files.push(("crates/a/src/lib.rs", &line));
        check(&tree(&files))
    }

    /// The book lists exactly the generated pages: a package page that is
    /// missing, listed twice or has no package each fail; the exact list passes.
    #[test]
    fn the_summary_lists_exactly_the_generated_pages() {
        let all = [
            "guides/usage.md",
            "guides/optimization.md",
            "guides/crates/a.md",
        ];
        assert_eq!(with_summary(&all), Vec::<String>::new());
        let missing = with_summary(&all[..2]);
        assert!(
            missing.len() == 1 && missing[0].contains("guides/crates/a.md"),
            "{missing:?}"
        );
        let twice = with_summary(&[all[0], all[1], all[2], all[2]]);
        assert!(
            twice.len() == 1 && twice[0].contains("2 times"),
            "{twice:?}"
        );
        let extra = with_summary(&[all[0], all[1], all[2], "guides/crates/gone.md"]);
        assert!(
            extra.len() == 1 && extra[0].contains("no guide or package"),
            "{extra:?}"
        );
    }

    /// A crate root links its book page: a root without the line fails, the
    /// root with it passes, and a package with no Rust root is not asked.
    #[test]
    fn a_crate_root_links_its_book_page() {
        let all = summary(&[
            "guides/usage.md",
            "guides/optimization.md",
            "guides/crates/a.md",
        ]);
        let mut files = base("", "", "");
        files.push((SUMMARY_PATH, &all));
        files.push(("crates/a/src/lib.rs", "//! Docs without the link.\n"));
        let problems = check(&tree(&files));
        assert!(
            problems.len() == 1 && problems[0].contains("crates/a/src/lib.rs"),
            "{problems:?}"
        );
        files.pop();
        assert_eq!(check(&tree(&files)), Vec::<String>::new());
    }

    /// The check runs generation without writing: a guide whose link target was
    /// renamed or deleted fails it, and the same tree with the target present
    /// passes.
    #[test]
    fn the_check_fails_when_a_linked_file_is_gone() {
        let all = summary(&[
            "guides/usage.md",
            "guides/optimization.md",
            "guides/crates/a.md",
        ]);
        let mut files = base("", "", "[r](README.md)\n");
        files.push((SUMMARY_PATH, &all));
        assert_eq!(check(&tree(&files)), Vec::<String>::new());
        files.retain(|(path, _)| *path != "crates/a/README.md");
        let problems = check(&tree(&files));
        assert!(
            problems.len() == 1 && problems[0].contains("crates/a/README.md does not exist"),
            "{problems:?}"
        );
    }
}
