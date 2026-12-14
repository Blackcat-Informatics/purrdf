// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Builds the C distribution of `libpurrdf` directly through Cargo.
//!
//! Two commands, both run from the repository root:
//!
//! * `purrdf-capi-bundle` builds the cdylib (with its SONAME) and the staticlib
//!   into a private target directory, writes the pkg-config file, assembles the
//!   installed tree under `target/dist/`, and packs it into
//!   `target/dist/purrdf-capi-<version>-<host>.tar.gz`, after the license audit
//!   and the C smoke program have run against that archive. The header in the
//!   archive is the committed `crates/rdf-capi/include/purrdf.h`, copied
//!   verbatim and read back out of the extracted archive for a byte comparison.
//! * `purrdf-capi-bundle header --check` verifies the committed header without
//!   building: every `extern "C"` function that `crates/rdf-capi/src` exports
//!   with `no_mangle` is declared in the header, every function the header
//!   declares is exported, and the `PURRDF_MAJOR`, `PURRDF_MINOR` and
//!   `PURRDF_PATCH` macros equal the workspace version in the root `Cargo.toml`.
//!
//! The header is a hand-maintained contract. The check compares function names
//! only: it does not compare parameter or return types, struct layouts, constants
//! or enum values, and it sees only exports written out as items, not exports a
//! macro expands to. The signature freeze in `tests/abi_signatures.rs` and the
//! ABI tests in `tests/abi.rs` cover those.

use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

/// The SONAME every Linux build of the cdylib carries.
const SONAME: &str = "libpurrdf.so.5";
/// The one-line description of the pkg-config file.
const DESCRIPTION: &str = "PurRDF purrdf semantic RDF-1.2 C-ABI";
/// The crate version; the workspace inherits one version for every member.
const VERSION: &str = env!("CARGO_PKG_VERSION");
/// The manifest directory of this crate, two levels below the repository root.
const CRATE_DIR: &str = env!("CARGO_MANIFEST_DIR");

fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let outcome = match arguments
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        [] => bundle(),
        ["header", "--check"] => check_header(),
        _ => Err("usage: purrdf-capi-bundle [header --check]".to_owned()),
    };
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("FAIL: {message}");
            ExitCode::FAILURE
        }
    }
}

fn repository_root() -> Result<PathBuf, String> {
    Path::new(CRATE_DIR)
        .join("../..")
        .canonicalize()
        .map_err(|error| format!("repository root: {error}"))
}

/// Runs a command in the repository root and returns its standard output
/// followed by its standard error on success, so a caller can read both the
/// version report and rustc's notes.
fn run(root: &Path, program: &str, arguments: &[&str]) -> Result<String, String> {
    let output = Command::new(program)
        .args(arguments)
        .current_dir(root)
        .output()
        .map_err(|error| format!("{program}: {error}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    if !output.status.success() {
        return Err(format!(
            "{program} {} failed:\n{stderr}",
            arguments.join(" ")
        ));
    }
    Ok(format!("{stdout}{stderr}"))
}

fn committed_header(root: &Path) -> PathBuf {
    root.join("crates/rdf-capi/include/purrdf.h")
}

/// Returns the `version` of the root manifest's `[workspace.package]` table.
fn workspace_version(manifest: &str) -> Result<String, String> {
    let mut in_package = false;
    for line in manifest.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_package = line == "[workspace.package]";
        } else if in_package
            && let Some(rest) = line.strip_prefix("version")
            && let Some(value) = rest.trim_start().strip_prefix('=')
        {
            let value = value.trim();
            return value
                .strip_prefix('"')
                .and_then(|text| text.split_once('"'))
                .map(|(version, _)| version.to_owned())
                .ok_or_else(|| format!("workspace version is not a quoted string: {value}"));
        }
    }
    Err("the root Cargo.toml has no [workspace.package] version".to_owned())
}

/// Returns the value of the one `#define NAME <digits>` line of `header`.
fn header_number(header: &str, name: &str) -> Result<String, String> {
    let mut found = header.lines().filter_map(|line| {
        let mut words = line.split_whitespace();
        (words.next() == Some("#define") && words.next() == Some(name))
            .then(|| words.next().unwrap_or_default().to_owned())
    });
    match (found.next(), found.next()) {
        (Some(value), None) if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) => {
            Ok(value)
        }
        (None, _) => Err(format!("the header defines no {name}")),
        _ => Err(format!(
            "the header defines {name} more than once or not as a number"
        )),
    }
}

/// Refuses a header whose version macros differ from the workspace version.
fn check_version_macros(header: &str, version: &str) -> Result<(), String> {
    let mut parts = version.split('.');
    let mut mismatches = Vec::new();
    for name in ["PURRDF_MAJOR", "PURRDF_MINOR", "PURRDF_PATCH"] {
        let expected = parts.next().unwrap_or_default();
        let actual = header_number(header, name)?;
        if actual != expected {
            mismatches.push(format!(
                "{name} is {actual}, the workspace version {version} needs {expected}"
            ));
        }
    }
    if mismatches.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "crates/rdf-capi/include/purrdf.h carries a stale version: {}",
            mismatches.join("; ")
        ))
    }
}

/// A lexical token of Rust source, with comments removed.
#[derive(Debug, PartialEq, Eq)]
enum Token {
    Ident(String),
    Str(String),
    Punct(char),
}

/// Splits Rust source into identifiers, string literals and punctuation,
/// dropping comments, so an attribute inside a comment or a string is not seen.
fn rust_tokens(source: &str) -> Vec<Token> {
    let chars: Vec<char> = source.chars().collect();
    let mut tokens = Vec::new();
    let mut at = 0;
    while at < chars.len() {
        let c = chars[at];
        if c == '/' && chars.get(at + 1) == Some(&'/') {
            while at < chars.len() && chars[at] != '\n' {
                at += 1;
            }
        } else if c == '/' && chars.get(at + 1) == Some(&'*') {
            let mut depth = 0_usize;
            while at < chars.len() {
                if chars[at] == '/' && chars.get(at + 1) == Some(&'*') {
                    depth += 1;
                    at += 2;
                } else if chars[at] == '*' && chars.get(at + 1) == Some(&'/') {
                    depth -= 1;
                    at += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    at += 1;
                }
            }
        } else if c == '"' {
            at += 1;
            let mut text = String::new();
            while at < chars.len() && chars[at] != '"' {
                if chars[at] == '\\' {
                    at += 1;
                }
                if let Some(&next) = chars.get(at) {
                    text.push(next);
                }
                at += 1;
            }
            at += 1;
            tokens.push(Token::Str(text));
        } else if c == 'r'
            && matches!(chars.get(at + 1), Some('"' | '#'))
            && raw_string_hashes(&chars, at + 1).is_some()
        {
            let hashes = raw_string_hashes(&chars, at + 1).unwrap_or(0);
            at += 2 + hashes;
            let mut text = String::new();
            while at < chars.len() {
                if chars[at] == '"'
                    && chars[at + 1..].iter().take(hashes).all(|&h| h == '#')
                    && chars.len() >= at + 1 + hashes
                {
                    at += 1 + hashes;
                    break;
                }
                text.push(chars[at]);
                at += 1;
            }
            tokens.push(Token::Str(text));
        } else if c == '\'' {
            // A character literal is skipped; a lifetime keeps its identifier.
            if chars.get(at + 1) == Some(&'\\') {
                at += 2;
                while at < chars.len() && chars[at] != '\'' {
                    at += 1;
                }
                at += 1;
            } else if chars.get(at + 2) == Some(&'\'') {
                at += 3;
            } else {
                at += 1;
            }
        } else if c.is_alphanumeric() || c == '_' {
            let start = at;
            while at < chars.len() && (chars[at].is_alphanumeric() || chars[at] == '_') {
                at += 1;
            }
            tokens.push(Token::Ident(chars[start..at].iter().collect()));
        } else {
            if !c.is_whitespace() {
                tokens.push(Token::Punct(c));
            }
            at += 1;
        }
    }
    tokens
}

/// Returns the number of `#` before the opening quote when a raw string
/// literal begins at `at` (just after the `r`).
fn raw_string_hashes(chars: &[char], at: usize) -> Option<usize> {
    let hashes = chars[at..].iter().take_while(|&&c| c == '#').count();
    (chars.get(at + hashes) == Some(&'"')).then_some(hashes)
}

/// Returns the names of the `pub extern "C" fn` items that carry `no_mangle`,
/// in either its bare or its `unsafe(...)` attribute form.
fn exported_functions(source: &str) -> Vec<String> {
    let tokens = rust_tokens(source);
    let ident = |at: usize, word: &str| matches!(tokens.get(at), Some(Token::Ident(found)) if found == word);
    let punct = |at: usize, mark: char| tokens.get(at) == Some(&Token::Punct(mark));
    let mut names = Vec::new();
    for start in 0..tokens.len() {
        if !ident(start, "no_mangle") {
            continue;
        }
        let mut at = start;
        while at < tokens.len() && !punct(at, ']') {
            at += 1;
        }
        at += 1;
        // Further attributes between `no_mangle` and the item.
        while punct(at, '#') && punct(at + 1, '[') {
            let mut depth = 0_usize;
            while at < tokens.len() {
                if punct(at, '[') {
                    depth += 1;
                } else if punct(at, ']') {
                    depth -= 1;
                    if depth == 0 {
                        at += 1;
                        break;
                    }
                }
                at += 1;
            }
        }
        if ident(at, "pub") {
            at += 1;
            if punct(at, '(') {
                while at < tokens.len() && !punct(at, ')') {
                    at += 1;
                }
                at += 1;
            }
        }
        if ident(at, "unsafe") {
            at += 1;
        }
        if ident(at, "extern")
            && tokens.get(at + 1) == Some(&Token::Str("C".to_owned()))
            && ident(at + 2, "fn")
            && let Some(Token::Ident(name)) = tokens.get(at + 3)
        {
            names.push(name.clone());
        }
    }
    names
}

/// Collects the exported function names of every source file under `directory`,
/// except the bundle binaries.
fn exported_symbols(directory: &Path, out: &mut BTreeSet<String>) -> Result<(), String> {
    let mut entries: Vec<_> = fs::read_dir(directory)
        .map_err(|error| format!("{}: {error}", directory.display()))?
        .collect::<Result<_, _>>()
        .map_err(|error| error.to_string())?;
    entries.sort_by_key(fs::DirEntry::file_name);
    for entry in entries {
        let path = entry.path();
        if entry
            .file_type()
            .map_err(|error| error.to_string())?
            .is_dir()
        {
            if entry.file_name() != "bin" {
                exported_symbols(&path, out)?;
            }
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            let source = fs::read_to_string(&path)
                .map_err(|error| format!("{}: {error}", path.display()))?;
            out.extend(exported_functions(&source));
        }
    }
    Ok(())
}

/// Returns the names of the functions the header declares: every top-level
/// statement outside a `typedef` and a braced definition that has a parameter
/// list, named by the identifier before its first parenthesis.
fn declared_functions(header: &str) -> BTreeSet<String> {
    let mut code = String::new();
    let mut in_comment = false;
    let mut continued = false;
    for line in header.lines() {
        let mut rest = line;
        let mut kept = String::new();
        while !rest.is_empty() {
            if in_comment {
                match rest.find("*/") {
                    Some(end) => {
                        in_comment = false;
                        rest = &rest[end + 2..];
                    }
                    None => rest = "",
                }
            } else if let Some(start) = rest.find("/*") {
                kept.push_str(&rest[..start]);
                in_comment = true;
                rest = &rest[start + 2..];
            } else {
                kept.push_str(rest);
                rest = "";
            }
        }
        let kept = kept.split("//").next().unwrap_or_default();
        let preprocessor = continued || kept.trim_start().starts_with('#');
        continued = preprocessor && kept.trim_end().ends_with('\\');
        if !preprocessor {
            code.push_str(kept);
            code.push('\n');
        }
    }
    let mut names = BTreeSet::new();
    let mut statement = String::new();
    let mut depth = 0_usize;
    let mut wrappers = 0_usize;
    for c in code.chars() {
        // The `extern "C" { … }` wrapper does not nest the declarations inside it.
        if c == '{' && statement.trim() == "extern \"C\"" {
            statement.clear();
            wrappers += 1;
            continue;
        }
        if c == '}' && depth == 0 && wrappers > 0 {
            wrappers -= 1;
            statement.clear();
            continue;
        }
        match c {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            _ => {}
        }
        if c == ';' && depth == 0 {
            if let Some(name) = declared_name(&statement) {
                names.insert(name);
            }
            statement.clear();
        } else {
            statement.push(c);
        }
    }
    names
}

/// Returns the function a header statement declares, or `None` for a typedef,
/// a braced definition or a statement without a parameter list.
fn declared_name(statement: &str) -> Option<String> {
    let statement = statement.trim();
    if statement.starts_with("typedef") || statement.contains('{') {
        return None;
    }
    let before = statement[..statement.find('(')?].trim_end();
    let name: String = before
        .chars()
        .rev()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    (!name.is_empty()).then_some(name)
}

/// Refuses a header whose function declarations differ from the exports.
fn check_symbols(exported: &BTreeSet<String>, declared: &BTreeSet<String>) -> Result<(), String> {
    let undeclared: Vec<&str> = exported.difference(declared).map(String::as_str).collect();
    let unexported: Vec<&str> = declared.difference(exported).map(String::as_str).collect();
    if undeclared.is_empty() && unexported.is_empty() {
        return Ok(());
    }
    let mut message =
        String::from("crates/rdf-capi/include/purrdf.h and the exported symbols differ:");
    if !undeclared.is_empty() {
        message.push_str("\n  exported by purrdf-capi but not declared in the header: ");
        message.push_str(&undeclared.join(", "));
    }
    if !unexported.is_empty() {
        message.push_str("\n  declared in the header but not exported by purrdf-capi: ");
        message.push_str(&unexported.join(", "));
    }
    Err(message)
}

/// Verifies the committed header against the exported symbols and the
/// workspace version, and returns its text.
fn verified_header(root: &Path) -> Result<String, String> {
    let header = fs::read_to_string(committed_header(root))
        .map_err(|error| format!("read committed header: {error}"))?;
    let manifest = fs::read_to_string(root.join("Cargo.toml"))
        .map_err(|error| format!("read root Cargo.toml: {error}"))?;
    check_version_macros(&header, &workspace_version(&manifest)?)?;
    let mut exported = BTreeSet::new();
    exported_symbols(&root.join("crates/rdf-capi/src"), &mut exported)?;
    check_symbols(&exported, &declared_functions(&header))?;
    Ok(header)
}

fn check_header() -> Result<(), String> {
    verified_header(&repository_root()?)?;
    println!(
        "OK: committed purrdf.h declares exactly the exported functions and carries the workspace version"
    );
    Ok(())
}

/// Returns the native libraries rustc requires of a linked staticlib, from the
/// note rustc prints for `--print native-static-libs`.
fn native_static_libs(stderr: &str) -> Result<String, String> {
    const PREFIX: &str = "note: native-static-libs: ";
    stderr
        .lines()
        .find_map(|line| line.strip_prefix(PREFIX))
        .map(str::to_owned)
        .ok_or_else(|| "rustc reported no native-static-libs note".to_owned())
}

fn pkg_config(native: &str) -> String {
    format!(
        "prefix=${{pcfiledir}}/../..\n\
         exec_prefix=${{prefix}}\n\
         libdir=${{prefix}}/lib\n\
         includedir=${{prefix}}/include\n\n\
         Name: purrdf\n\
         Description: {DESCRIPTION}\n\
         Version: {VERSION}\n\
         Libs: -L${{libdir}} -lpurrdf\n\
         Cflags: -I${{includedir}}/purrdf\n\
         Libs.private: {native}\n"
    )
}

fn host_triple(root: &Path) -> Result<String, String> {
    let rustc = run(root, "rustc", &["-vV"])?;
    rustc
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .map(str::to_owned)
        .ok_or_else(|| "rustc -vV reported no host triple".to_owned())
}

fn copy_tree(source: &Path, destination: &Path) -> Result<(), String> {
    fs::create_dir_all(destination)
        .map_err(|error| format!("{}: {error}", destination.display()))?;
    for entry in fs::read_dir(source).map_err(|error| format!("{}: {error}", source.display()))? {
        let entry = entry.map_err(|error| format!("{}: {error}", source.display()))?;
        let target = destination.join(entry.file_name());
        if entry
            .file_type()
            .map_err(|error| error.to_string())?
            .is_dir()
        {
            copy_tree(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), &target)
                .map_err(|error| format!("{}: {error}", target.display()))?;
        }
    }
    Ok(())
}

fn files_under(directory: &Path, relative: &str, out: &mut Vec<String>) -> Result<(), String> {
    let mut entries: Vec<_> = fs::read_dir(directory)
        .map_err(|error| format!("{}: {error}", directory.display()))?
        .collect::<Result<_, _>>()
        .map_err(|error| error.to_string())?;
    entries.sort_by_key(fs::DirEntry::file_name);
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = format!("{relative}/{name}");
        if entry
            .file_type()
            .map_err(|error| error.to_string())?
            .is_dir()
        {
            files_under(&entry.path(), &path, out)?;
        } else {
            out.push(path);
        }
    }
    Ok(())
}

/// Packs `name/…` from `work` into a gzip-compressed tar with fixed owners,
/// times and modes, so the archive bytes depend only on its content.
fn pack(root: &Path, work: &Path, name: &str, archive: &Path) -> Result<(), String> {
    let mut files = Vec::new();
    files_under(&work.join(name), name, &mut files)?;
    let mut tar = Command::new("tar")
        .args([
            "--sort=name",
            "--owner=0",
            "--group=0",
            "--numeric-owner",
            "--mtime=@0",
            "--mode=u=rwX,go=rX",
            "--no-recursion",
            "-C",
        ])
        .arg(work)
        .args(["-cf", "-", "-T", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .current_dir(root)
        .spawn()
        .map_err(|error| format!("tar: {error}"))?;
    if let Some(mut stdin) = tar.stdin.take() {
        stdin
            .write_all(files.join("\n").as_bytes())
            .map_err(|error| format!("tar file list: {error}"))?;
    }
    let sink =
        fs::File::create(archive).map_err(|error| format!("{}: {error}", archive.display()))?;
    let gzip = Command::new("gzip")
        .args(["-n", "-9"])
        .stdin(tar.stdout.take().ok_or("tar produced no stdout")?)
        .stdout(sink)
        .status()
        .map_err(|error| format!("gzip: {error}"))?;
    let tar_status = tar.wait().map_err(|error| format!("tar: {error}"))?;
    if !tar_status.success() || !gzip.success() {
        return Err(format!("packing {} failed", archive.display()));
    }
    Ok(())
}

fn bundle() -> Result<(), String> {
    if !cfg!(target_os = "linux") {
        return Err("the C distribution's SONAME is defined for Linux builds only".to_owned());
    }
    let root = repository_root()?;
    run(
        &root,
        "python3",
        &["scripts/package-licenses.py", "--profile", "c", "--check"],
    )?;
    let host = host_triple(&root)?;
    let name = format!("purrdf-capi-{VERSION}-{host}");
    let dist = root.join("target/dist");
    let work = dist.join(format!("work-{}", std::process::id()));
    fs::create_dir_all(&work).map_err(|error| format!("{}: {error}", work.display()))?;
    let built = assemble(&root, &host, &name, &dist, &work);
    let removed =
        fs::remove_dir_all(&work).map_err(|error| format!("remove {}: {error}", work.display()));
    match (built, removed) {
        (Ok(archive), Ok(())) => {
            println!("{}", archive.display());
            Ok(())
        }
        (Ok(_), Err(removal)) => Err(removal),
        (Err(failure), Ok(())) => Err(failure),
        (Err(failure), Err(removal)) => Err(format!("{failure}\n{removal}")),
    }
}

/// Builds, assembles, packs and qualifies the bundle inside `work`, returning
/// the archive path.
fn assemble(
    root: &Path,
    host: &str,
    name: &str,
    dist: &Path,
    work: &Path,
) -> Result<PathBuf, String> {
    let build = work.join("build");
    fs::create_dir_all(&build).map_err(|error| format!("{}: {error}", build.display()))?;
    let target = build.to_string_lossy().into_owned();
    let soname_arg = format!("link-arg=-Wl,-soname,{SONAME}");

    run(
        root,
        "cargo",
        &[
            "rustc",
            "-p",
            "purrdf-capi",
            "--locked",
            "--release",
            "--lib",
            "--crate-type",
            "cdylib",
            "--target",
            host,
            "--target-dir",
            &target,
            "--",
            "-C",
            &soname_arg,
        ],
    )?;
    let stderr = run(
        root,
        "cargo",
        &[
            "rustc",
            "-p",
            "purrdf-capi",
            "--locked",
            "--release",
            "--lib",
            "--crate-type",
            "staticlib",
            "--target",
            host,
            "--target-dir",
            &target,
            "--",
            "--print",
            "native-static-libs",
        ],
    )?;
    let native = native_static_libs(&stderr)?;
    let cdylib = build.join(host).join("release/libpurrdf.so");
    let staticlib = build.join(host).join("release/libpurrdf.a");
    for artifact in [&cdylib, &staticlib] {
        if !artifact.is_file() {
            return Err(format!("cargo built no {}", artifact.display()));
        }
    }

    let tree = work.join(name);
    let library = tree.join("lib");
    fs::create_dir_all(library.join("pkgconfig")).map_err(|error| error.to_string())?;
    let header_directory = tree.join("include/purrdf");
    fs::create_dir_all(&header_directory).map_err(|error| error.to_string())?;
    fs::write(header_directory.join("purrdf.h"), verified_header(root)?)
        .map_err(|error| format!("header: {error}"))?;
    let versioned = format!("libpurrdf.so.{VERSION}");
    for destination in ["libpurrdf.so", SONAME, versioned.as_str()] {
        fs::copy(&cdylib, library.join(destination))
            .map_err(|error| format!("{destination}: {error}"))?;
    }
    fs::copy(&staticlib, library.join("libpurrdf.a"))
        .map_err(|error| format!("libpurrdf.a: {error}"))?;
    fs::write(library.join("pkgconfig/purrdf.pc"), pkg_config(&native))
        .map_err(|error| format!("purrdf.pc: {error}"))?;
    fs::copy(
        root.join("crates/rdf-capi/README.md"),
        tree.join("README.md"),
    )
    .map_err(|error| format!("README.md: {error}"))?;
    let notices = root.join("crates/rdf-capi/licenses");
    copy_tree(&notices, &tree.join("licenses"))?;
    copy_tree(&notices, &tree.join("share/purrdf/licenses"))?;
    run(
        root,
        "python3",
        &[
            "scripts/package-licenses.py",
            "--runtime-dir",
            &tree.join("licenses/runtime").to_string_lossy(),
        ],
    )?;
    copy_tree(
        &tree.join("licenses/runtime"),
        &tree.join("share/purrdf/licenses/runtime"),
    )?;

    let archive = dist.join(format!("{name}.tar.gz"));
    pack(root, work, name, &archive)?;
    let receipt = dist.join(format!("{name}.license-receipt.json"));
    run(
        root,
        "python3",
        &[
            "scripts/package-licenses.py",
            "--profile",
            "c",
            "--audit",
            &archive.to_string_lossy(),
            "--receipt",
            &receipt.to_string_lossy(),
        ],
    )?;
    qualify(root, &archive, &work.join("extracted"), name)?;
    Ok(archive)
}

/// Links and runs the C acceptance program against the extracted archive, the
/// same bytes a consumer receives.
fn qualify(root: &Path, archive: &Path, directory: &Path, name: &str) -> Result<(), String> {
    fs::create_dir_all(directory).map_err(|error| error.to_string())?;
    run(
        root,
        "tar",
        &[
            "-xzf",
            &archive.to_string_lossy(),
            "-C",
            &directory.to_string_lossy(),
        ],
    )?;
    let installed = directory.join(name);
    let packed = fs::read(installed.join("include/purrdf/purrdf.h"))
        .map_err(|error| format!("read the packed header: {error}"))?;
    let committed = fs::read(committed_header(root))
        .map_err(|error| format!("read committed header: {error}"))?;
    if packed != committed {
        return Err(
            "the header in the archive differs from crates/rdf-capi/include/purrdf.h".to_owned(),
        );
    }
    let pkgconfig = installed
        .join("lib/pkgconfig")
        .to_string_lossy()
        .into_owned();
    let prefix = run_with_path(root, &pkgconfig, &["--variable=prefix", "purrdf"])?;
    if Path::new(prefix.trim()).canonicalize().ok().as_deref()
        != installed.canonicalize().ok().as_deref()
    {
        return Err("C bundle pkg-config prefix does not resolve to its extraction".to_owned());
    }
    let flags = pkg_config_words(&run_with_path(
        root,
        &pkgconfig,
        &["--cflags", "--libs", "purrdf"],
    )?)?;
    let program = directory.join("purrdf-installed-smoke");
    let compiler = std::env::var("CC").unwrap_or_else(|_| "cc".to_owned());
    let mut words = compiler.split_whitespace();
    let Some(compiler_program) = words.next() else {
        return Err("CC is set but names no compiler".to_owned());
    };
    let mut compile = Command::new(compiler_program);
    compile
        .current_dir(root)
        .args(words)
        .args(["-std=c11", "crates/rdf-capi/tests/smoke.c"])
        .args(&flags)
        .arg("-o")
        .arg(&program);
    let compiled = compile
        .status()
        .map_err(|error| format!("{compiler}: {error}"))?;
    if !compiled.success() {
        return Err("the C smoke program did not compile against the bundle".to_owned());
    }
    let library = installed.join("lib").to_string_lossy().into_owned();
    let corpus = "crates/sparql-conformance/entailment-suite/w3c-owl2-rl";
    let smoke = Command::new(&program)
        .current_dir(root)
        .env(
            "LD_LIBRARY_PATH",
            join_path(&library, std::env::var("LD_LIBRARY_PATH").ok()),
        )
        .args([
            "crates/rdf/tests/fixtures/okf-terms.trig",
            "crates/rdf/tests/fixtures/okf-terms.json",
            "crates/validate/tests/fixtures/regime-boundary.vectors",
            &format!("{corpus}/cases/webont-imports-011/premise.rdf"),
            &format!("{corpus}/cases/webont-imports-011/conclusion.rdf"),
            &format!("{corpus}/imports/support011-A.rdf"),
        ])
        .status()
        .map_err(|error| format!("smoke program: {error}"))?;
    if !smoke.success() {
        return Err("the C smoke program failed against the bundle".to_owned());
    }
    println!("C smoke OK");
    Ok(())
}

/// Splits `pkg-config` output into arguments the way pkg-config quotes them:
/// whitespace separates words and a backslash makes the next character literal,
/// including a space inside a path.
fn pkg_config_words(output: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut started = false;
    let mut characters = output.chars();
    while let Some(character) = characters.next() {
        if character == '\\' {
            let Some(literal) = characters.next() else {
                return Err("pkg-config output ends inside a backslash escape".to_owned());
            };
            word.push(literal);
            started = true;
        } else if character.is_whitespace() {
            if started {
                words.push(std::mem::take(&mut word));
                started = false;
            }
        } else {
            word.push(character);
            started = true;
        }
    }
    if started {
        words.push(word);
    }
    Ok(words)
}

fn join_path(first: &str, rest: Option<String>) -> String {
    match rest {
        Some(rest) if !rest.is_empty() => format!("{first}:{rest}"),
        _ => first.to_owned(),
    }
}

/// Runs `pkg-config` with `PKG_CONFIG_PATH` naming the bundle's own directory.
fn run_with_path(root: &Path, pkgconfig: &str, arguments: &[&str]) -> Result<String, String> {
    let output = Command::new("pkg-config")
        .args(arguments)
        .env("PKG_CONFIG_PATH", pkgconfig)
        .current_dir(root)
        .output()
        .map_err(|error| format!("pkg-config: {error}"))?;
    if !output.status.success() {
        return Err(format!("pkg-config {} failed", arguments.join(" ")));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEADER: &str = "#define PURRDF_MAJOR 5\n#define PURRDF_MINOR 1\n#define PURRDF_PATCH 2\n\
        /** doc; with ( parens ) */\n\
        typedef int32_t (*PurrdfWriteCallback)(const uint8_t *chunk, void *user_data);\n\
        typedef struct PurrdfThing { int x; } PurrdfThing;\n\
        #ifdef __cplusplus\n\
        extern \"C\" {\n\
        #endif\n\
        const struct PurrdfThing *purrdf_thing_new(\n    int32_t a,\n    int32_t b);\n\
        void purrdf_thing_free(struct PurrdfThing *thing);\n\
        }  // extern \"C\"\n";

    #[test]
    fn exports_are_found_in_both_attribute_forms_and_not_in_comments_or_strings() {
        let source = r##"
            // #[no_mangle] pub extern "C" fn in_a_comment() {}
            const TEXT: &str = r#"#[unsafe(no_mangle)] pub extern "C" fn in_a_string() {}"#;
            #[unsafe(no_mangle)]
            pub extern "C" fn purrdf_a() {}
            #[no_mangle]
            #[allow(clippy::missing_safety_doc)]
            pub unsafe extern "C" fn purrdf_b(x: *const u8) {}
            #[unsafe(no_mangle)]
            pub static PURRDF_STATIC: u8 = 0;
            pub extern "C" fn not_exported() {}
        "##;
        assert_eq!(exported_functions(source), ["purrdf_a", "purrdf_b"]);
    }

    #[test]
    fn declarations_come_from_prototypes_only() {
        let declared: Vec<_> = declared_functions(HEADER).into_iter().collect();
        assert_eq!(declared, ["purrdf_thing_free", "purrdf_thing_new"]);
    }

    #[test]
    fn a_symbol_mismatch_names_each_side_and_a_match_passes() {
        let set = |names: &[&str]| {
            names
                .iter()
                .map(|n| (*n).to_owned())
                .collect::<BTreeSet<_>>()
        };
        assert!(check_symbols(&set(&["a", "b"]), &set(&["a", "b"])).is_ok());
        let message = check_symbols(&set(&["a", "b"]), &set(&["b", "c"])).unwrap_err();
        assert!(
            message.contains("not declared in the header: a"),
            "{message}"
        );
        assert!(
            message.contains("not exported by purrdf-capi: c"),
            "{message}"
        );
    }

    #[test]
    fn a_stale_version_macro_is_refused_and_the_current_one_passes() {
        assert!(check_version_macros(HEADER, "5.1.2").is_ok());
        let message = check_version_macros(HEADER, "5.2.0").unwrap_err();
        assert!(message.contains("PURRDF_MINOR is 1"), "{message}");
        assert!(check_version_macros("#define PURRDF_MAJOR 5\n", "5.1.2").is_err());
    }

    #[test]
    fn the_workspace_version_is_read_from_its_package_table() {
        let manifest = "[workspace]\nversion = \"9.9.9\"\n[workspace.package]\nedition = \"2024\"\nversion = \"5.1.2\"\n";
        assert_eq!(workspace_version(manifest).as_deref(), Ok("5.1.2"));
        assert!(workspace_version("[package]\nversion = \"1.0.0\"\n").is_err());
    }

    #[test]
    fn the_committed_header_declares_exactly_the_exported_functions() {
        let root = repository_root().expect("repository root");
        verified_header(&root).expect("committed header is consistent with the crate");
    }

    #[test]
    fn pkg_config_words_honour_backslash_escaped_spaces() {
        assert_eq!(
            pkg_config_words("-I/opt/my\\ prefix/include -L/opt/my\\ prefix/lib -lpurrdf\n"),
            Ok(vec![
                "-I/opt/my prefix/include".to_owned(),
                "-L/opt/my prefix/lib".to_owned(),
                "-lpurrdf".to_owned(),
            ])
        );
        assert_eq!(
            pkg_config_words("-Ia -lb"),
            Ok(vec!["-Ia".to_owned(), "-lb".to_owned()])
        );
        assert!(pkg_config_words("-Ia\\").is_err());
    }

    #[test]
    fn native_libraries_come_from_rustc_note_only() {
        let stderr = "warning: something\nnote: native-static-libs: -lgcc_s -lc\n";
        assert_eq!(native_static_libs(stderr).as_deref(), Ok("-lgcc_s -lc"));
        assert!(native_static_libs("warning: nothing\n").is_err());
    }
}
