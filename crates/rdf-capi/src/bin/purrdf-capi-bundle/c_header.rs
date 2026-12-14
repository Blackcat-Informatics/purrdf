// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Generates `crates/rdf-capi/include/purrdf.h` from the sources of `purrdf-capi`.
//!
//! The header is the SemVer-frozen ABI contract, and this module is its single
//! source: [`generate`] reads the crate with the reader in [`crate::rust_source`]
//! and writes every declaration the C ABI carries, so a changed parameter, return
//! type, struct field, discriminant, constant or doc comment changes the output.
//! `header --check` compares that output byte for byte with the committed file and
//! `header --write` replaces the file with it.
//!
//! # Layout
//!
//! The text is laid out as follows, which is the layout the committed header has
//! always had:
//!
//! 1. the licence, title and notice comments, the include guard and `pragma once`,
//!    the `PURRDF_MAJOR`, `PURRDF_MINOR` and `PURRDF_PATCH` macros (from the
//!    `[workspace.package]` version) and the standard includes;
//! 2. every `pub const` integer as a `#define`, in module and source order;
//! 3. every `#[repr(i32)]`/`#[repr(u32)]` enum, in the order of [`ENUM_ORDER`], as
//!    a C enum with a fixed underlying type under C++ and C23 and an integer
//!    typedef under older C. A source enum missing from [`ENUM_ORDER`], or a listed
//!    name with no source enum, is refused, so the exported enum set is a decision
//!    recorded here;
//! 4. every opaque handle struct reachable from an export, sorted by name, as
//!    `typedef struct Name Name;`;
//! 5. every `#[repr(C)]` struct and function-pointer alias reachable from an
//!    export, each after the types it contains, in the order the exports first use
//!    them, as an anonymous-struct typedef;
//! 6. every export, in module order (the `mod` order of `lib.rs`) and source
//!    order, as a prototype inside the `extern "C"` guard for C++.
//!
//! Doc comments are copied from `///` lines in the doxygen block style, so the
//! documentation a C reader sees is the rustdoc text.
//!
//! # Type spelling
//!
//! `*const T` is `const T *` and `*mut T` is `T *`; a pointer to a pointer
//! qualifies the inner pointer (`const char *const *`). `usize` is `size_t`.
//! `Option<unsafe extern "C" fn(..)>` is a nullable function pointer. Any other
//! type has no C spelling and is refused.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Write as _};
use std::fs;
use std::path::{Path, PathBuf};

use crate::rust_source::{self, Alias, Enum, Function, Item, SourceError, Struct, Ty};

/// The exported enums, in the order the header declares them.
const ENUM_ORDER: &[&str] = &[
    "PurrdfStatus",
    "PurrdfTermKind",
    "PurrdfDirection",
    "PurrdfGraphMatchKind",
    "PurrdfResultKind",
    "PurrdfGovernorFlag",
    "PurrdfResourceDimension",
    "PurrdfGovernorTripKind",
    "PurrdfStopCause",
    "PurrdfExpressionErrorCode",
    "PurrdfQueryOutcomeKind",
    "PurrdfEntailmentQueryOutcomeKind",
    "PurrdfUpdateOutcomeKind",
    "PurrdfPartialKind",
    "PurrdfShaclChangeScopeKind",
    "PurrdfSrlCheckLevel",
];

/// C and C++ keywords. A parameter or field named like one is spelled with a
/// trailing underscore, so the header compiles as C and as C++.
const KEYWORDS: &[&str] = &[
    "alignas",
    "alignof",
    "and",
    "and_eq",
    "asm",
    "auto",
    "bitand",
    "bitor",
    "bool",
    "break",
    "case",
    "catch",
    "char",
    "char16_t",
    "char32_t",
    "class",
    "compl",
    "concept",
    "const",
    "const_cast",
    "consteval",
    "constexpr",
    "constinit",
    "continue",
    "co_await",
    "co_return",
    "co_yield",
    "decltype",
    "default",
    "delete",
    "do",
    "double",
    "dynamic_cast",
    "else",
    "enum",
    "explicit",
    "export",
    "extern",
    "false",
    "float",
    "for",
    "friend",
    "goto",
    "if",
    "inline",
    "int",
    "long",
    "mutable",
    "namespace",
    "new",
    "noexcept",
    "not",
    "not_eq",
    "nullptr",
    "operator",
    "or",
    "or_eq",
    "private",
    "protected",
    "public",
    "register",
    "reinterpret_cast",
    "requires",
    "restrict",
    "return",
    "short",
    "signed",
    "sizeof",
    "static",
    "static_assert",
    "static_cast",
    "struct",
    "switch",
    "template",
    "this",
    "thread_local",
    "throw",
    "true",
    "try",
    "typedef",
    "typeid",
    "typename",
    "union",
    "unsigned",
    "using",
    "virtual",
    "void",
    "volatile",
    "wchar_t",
    "while",
    "xor",
    "xor_eq",
];

/// The C spelling of a parameter or field name.
fn c_name(name: &str) -> String {
    if KEYWORDS.contains(&name) {
        format!("{name}_")
    } else {
        name.to_owned()
    }
}

/// The longest prototype the generator writes on one line, `;` included.
const LINE_LENGTH: usize = 100;

/// The comments, guard and includes that open the header.
const PREAMBLE_HEAD: &str = "\
/* SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0 */
/* libpurrdf — the PURRDF purrdf semantic RDF-1.2 C-ABI. */
/* The committed ABI contract of libpurrdf: edit it together with crates/rdf-capi. */

#ifndef PURRDF_H
#define PURRDF_H

#pragma once

/* ABI contract: keep it in step with crates/rdf-capi/src; `make capi-check` verifies it. */
";

const PREAMBLE_INCLUDES: &str = "

#include <stdarg.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>

";

const POSTAMBLE: &str = "\
#ifdef __cplusplus
}  // extern \"C\"
#endif  // __cplusplus

#endif  /* PURRDF_H */
";

/// A failure to generate or to check the header.
#[derive(Debug)]
pub(crate) enum HeaderError {
    /// A source file or the committed header could not be read or written.
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    /// A source file uses a construct the reader does not support.
    Source(SourceError),
    /// The workspace version is not `major.minor.patch`.
    Version(String),
    /// The sources do not describe a consistent C ABI.
    Contract(String),
}

impl fmt::Display for HeaderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => write!(f, "{}: {source}", path.display()),
            Self::Source(error) => error.fmt(f),
            Self::Version(version) => write!(
                f,
                "the workspace version `{version}` is not `major.minor.patch` numbers"
            ),
            Self::Contract(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for HeaderError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Source(error) => Some(error),
            Self::Version(_) | Self::Contract(_) => None,
        }
    }
}

impl From<SourceError> for HeaderError {
    fn from(error: SourceError) -> Self {
        Self::Source(error)
    }
}

/// Appends formatted text. Writing to a `String` cannot fail, so the result
/// carries no information.
fn put(out: &mut String, text: fmt::Arguments<'_>) {
    let _ = out.write_fmt(text);
}

fn contract<T>(message: String) -> Result<T, HeaderError> {
    Err(HeaderError::Contract(message))
}

/// Generates the header text for the crate whose `src` directory is `src_dir`.
///
/// `version` is the workspace `major.minor.patch` version, written as the three
/// `PURRDF_*` version macros.
///
/// # Errors
///
/// Returns [`HeaderError`] when a source file cannot be read or uses a construct
/// outside the supported subset, when the version is malformed, or when the
/// sources reference a type they do not define, declare an enum outside
/// [`ENUM_ORDER`], or declare a name twice.
pub(crate) fn generate(src_dir: &Path, version: &str) -> Result<String, HeaderError> {
    let mut items = Vec::new();
    load_module(src_dir, "lib", &src_dir.join("lib.rs"), &mut items)?;
    emit(&items, version, ENUM_ORDER)
}

/// Reads `file` and, for each `mod name;` in it, the module file that holds it.
fn load_module(
    src_dir: &Path,
    label: &str,
    file: &Path,
    out: &mut Vec<Item>,
) -> Result<(), HeaderError> {
    let source = fs::read_to_string(file).map_err(|source| HeaderError::Io {
        path: file.to_path_buf(),
        source,
    })?;
    let relative = file.strip_prefix(src_dir).unwrap_or(file);
    let items = rust_source::parse(&relative.display().to_string(), &source)?;
    for item in items {
        if let Item::Module(name) = &item {
            let directory = if label == "lib" {
                src_dir.to_path_buf()
            } else {
                src_dir.join(label)
            };
            let flat = directory.join(format!("{name}.rs"));
            let nested = directory.join(name).join("mod.rs");
            let path = if flat.is_file() { flat } else { nested };
            load_module(src_dir, name, &path, out)?;
        } else {
            out.push(item);
        }
    }
    Ok(())
}

fn emit(items: &[Item], version: &str, enum_order: &[&str]) -> Result<String, HeaderError> {
    let mut numbers = version.split('.').map(str::parse::<u32>);
    let (Some(Ok(major)), Some(Ok(minor)), Some(Ok(patch)), None) = (
        numbers.next(),
        numbers.next(),
        numbers.next(),
        numbers.next(),
    ) else {
        return Err(HeaderError::Version(version.to_owned()));
    };

    let mut structs = BTreeMap::new();
    let mut enums = BTreeMap::new();
    let mut aliases = BTreeMap::new();
    let mut functions = Vec::new();
    let mut constants = Vec::new();
    for item in items {
        let name = match item {
            Item::Struct(s) => Some((&s.name, structs.insert(s.name.clone(), s).is_some())),
            Item::Enum(e) => Some((&e.name, enums.insert(e.name.clone(), e).is_some())),
            Item::Alias(a) => Some((&a.name, aliases.insert(a.name.clone(), a).is_some())),
            Item::Function(f) => {
                functions.push(f);
                None
            }
            Item::Const(c) => {
                constants.push(c);
                None
            }
            Item::Module(_) => None,
        };
        if let Some((name, true)) = name {
            return contract(format!("the type name {name} is declared twice"));
        }
    }
    check_unique(functions.iter().map(|f| f.name.as_str()), "function")?;
    check_unique(constants.iter().map(|c| c.name.as_str()), "constant")?;

    let mut out = String::new();
    out.push_str(PREAMBLE_HEAD);
    put(&mut out, format_args!("#define PURRDF_MAJOR {major}\n"));
    put(&mut out, format_args!("#define PURRDF_MINOR {minor}\n"));
    put(&mut out, format_args!("#define PURRDF_PATCH {patch}\n"));
    out.push_str(PREAMBLE_INCLUDES);

    for constant in &constants {
        write_docs(&mut out, &constant.docs, "");
        put(
            &mut out,
            format_args!("#define {} {}\n\n", constant.name, constant.value),
        );
    }

    let ordered_enums = ordered_enums(&enums, enum_order)?;
    for e in &ordered_enums {
        write_enum(&mut out, e)?;
    }

    let mut order = Order {
        structs: &structs,
        enums: &enums,
        aliases: &aliases,
        seen: BTreeSet::new(),
        opaque: BTreeSet::new(),
        plain: Vec::new(),
    };
    for function in &functions {
        for (_, ty) in &function.args {
            order.visit(ty, &function.name)?;
        }
        if let Some(ty) = &function.ret {
            order.visit(ty, &function.name)?;
        }
    }
    for name in &order.opaque {
        let Some(s) = structs.get(*name) else {
            continue;
        };
        write_docs(&mut out, &s.docs, "");
        put(&mut out, format_args!("typedef struct {name} {name};\n\n"));
    }
    for decl in &order.plain {
        match decl {
            Decl::Struct(s) => write_struct(&mut out, s)?,
            Decl::Alias(a) => write_alias(&mut out, a)?,
        }
    }

    out.push_str("#ifdef __cplusplus\nextern \"C\" {\n#endif // __cplusplus\n\n");
    for function in &functions {
        write_function(&mut out, function)?;
    }
    out.push_str(POSTAMBLE);
    Ok(out)
}

fn check_unique<'a>(names: impl Iterator<Item = &'a str>, kind: &str) -> Result<(), HeaderError> {
    let mut seen = BTreeSet::new();
    for name in names {
        if !seen.insert(name) {
            return contract(format!("the {kind} name {name} is declared twice"));
        }
    }
    Ok(())
}

fn ordered_enums<'a>(
    enums: &BTreeMap<String, &'a Enum>,
    enum_order: &[&str],
) -> Result<Vec<&'a Enum>, HeaderError> {
    let missing: Vec<&str> = enums
        .keys()
        .map(String::as_str)
        .filter(|name| !enum_order.contains(name))
        .collect();
    if !missing.is_empty() {
        return contract(format!(
            "the sources export enums the header generator does not place: {}; add them to \
             ENUM_ORDER in crates/rdf-capi/src/bin/purrdf-capi-bundle/c_header.rs",
            missing.join(", ")
        ));
    }
    enum_order
        .iter()
        .map(|name| {
            enums.get(*name).copied().map_or_else(
                || contract(format!("ENUM_ORDER names {name}, which no source declares")),
                Ok,
            )
        })
        .collect()
}

/// A declaration emitted between the enums and the prototypes.
enum Decl<'a> {
    Struct(&'a Struct),
    Alias(&'a Alias),
}

/// Walks the types an export mentions, children before the type that holds them.
struct Order<'a> {
    structs: &'a BTreeMap<String, &'a Struct>,
    enums: &'a BTreeMap<String, &'a Enum>,
    aliases: &'a BTreeMap<String, &'a Alias>,
    seen: BTreeSet<&'a str>,
    opaque: BTreeSet<&'a str>,
    plain: Vec<Decl<'a>>,
}

impl<'a> Order<'a> {
    fn visit(&mut self, ty: &'a Ty, user: &str) -> Result<(), HeaderError> {
        match ty {
            Ty::Prim(_) => Ok(()),
            Ty::Ptr { to, .. } | Ty::Array(to, _) => self.visit(to, user),
            Ty::FnPtr { args, ret } => {
                for (_, arg) in args {
                    self.visit(arg, user)?;
                }
                ret.as_deref().map_or(Ok(()), |r| self.visit(r, user))
            }
            Ty::Named(name) => {
                if self.enums.contains_key(name) {
                    return Ok(());
                }
                if let Some((key, s)) = self.structs.get_key_value(name) {
                    if self.seen.insert(key.as_str()) {
                        match &s.fields {
                            None => {
                                self.opaque.insert(key.as_str());
                            }
                            Some(fields) => {
                                for field in fields {
                                    self.visit(&field.ty, user)?;
                                }
                                self.plain.push(Decl::Struct(s));
                            }
                        }
                    }
                    return Ok(());
                }
                if let Some((key, a)) = self.aliases.get_key_value(name) {
                    if self.seen.insert(key.as_str()) {
                        self.visit(&a.ty, user)?;
                        self.plain.push(Decl::Alias(a));
                    }
                    return Ok(());
                }
                contract(format!(
                    "{user} mentions the type {name}, which the crate does not declare as a \
                     public struct, enum or alias"
                ))
            }
        }
    }
}

/// Writes doc lines as a doxygen block at `indent`; nothing for no docs.
fn write_docs(out: &mut String, docs: &[String], indent: &str) {
    if docs.is_empty() {
        return;
    }
    out.push_str(indent);
    out.push_str("/**\n");
    for line in docs {
        out.push_str(indent);
        out.push_str(" *");
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out.push_str(indent);
    out.push_str(" */\n");
}

/// `PurrdfGovernorFlag` as `PURRDF_GOVERNOR_FLAG`.
fn screaming_snake(name: &str) -> String {
    let mut out = String::new();
    let mut previous: Option<char> = None;
    for c in name.chars() {
        if c.is_uppercase() && previous.is_some_and(char::is_lowercase) {
            out.push('_');
        }
        out.extend(c.to_uppercase());
        previous = Some(c);
    }
    out
}

fn write_enum(out: &mut String, e: &Enum) -> Result<(), HeaderError> {
    let prefix = screaming_snake(&e.name);
    let repr = e.repr;
    write_docs(out, &e.docs, "");
    put(
        out,
        format_args!(
            "enum {name}\n#if defined(__cplusplus) || __STDC_VERSION__ >= 202311L\n  : {repr}\n\
         #endif // defined(__cplusplus) || __STDC_VERSION__ >= 202311L\n {{\n",
            name = e.name
        ),
    );
    for variant in &e.variants {
        write_docs(out, &variant.docs, "    ");
        put(
            out,
            format_args!(
                "    {prefix}_{} = {},\n",
                screaming_snake(&variant.name),
                variant.value
            ),
        );
    }
    put(
        out,
        format_args!(
            "}};\n#ifndef __cplusplus\n#if __STDC_VERSION__ >= 202311L\ntypedef enum {name} {name};\n\
         #else\ntypedef {repr} {name};\n#endif // __STDC_VERSION__ >= 202311L\n\
         #endif // __cplusplus\n\n",
            name = e.name
        ),
    );
    Ok(())
}

fn write_struct(out: &mut String, s: &Struct) -> Result<(), HeaderError> {
    write_docs(out, &s.docs, "");
    out.push_str("typedef struct {\n");
    for field in s.fields.iter().flatten() {
        write_docs(out, &field.docs, "    ");
        put(
            out,
            format_args!(
                "    {};\n",
                declare(&field.ty, &c_name(&field.name), false)?
            ),
        );
    }
    put(out, format_args!("}} {};\n\n", s.name));
    Ok(())
}

fn write_alias(out: &mut String, a: &Alias) -> Result<(), HeaderError> {
    write_docs(out, &a.docs, "");
    let Ty::FnPtr { args, ret } = &a.ty else {
        return contract(format!(
            "the alias {} must name a C function pointer; no other alias has a C spelling",
            a.name
        ));
    };
    let declarator = format!("(*{})({})", a.name, parameters(args)?);
    let ret = ret.as_deref();
    put(
        out,
        format_args!("typedef {};\n\n", declare_return(ret, &declarator)?),
    );
    Ok(())
}

fn parameters(args: &[(String, Ty)]) -> Result<String, HeaderError> {
    if args.is_empty() {
        return Ok("void".to_owned());
    }
    let rendered: Result<Vec<_>, _> = args
        .iter()
        .map(|(name, ty)| declare(ty, &c_name(name), false))
        .collect();
    Ok(rendered?.join(", "))
}

fn declare_return(ret: Option<&Ty>, declarator: &str) -> Result<String, HeaderError> {
    ret.map_or_else(
        || Ok(format!("void {declarator}")),
        |ty| declare(ty, declarator, false),
    )
}

/// Writes the declaration of `ty` named by `declarator`, in C declarator syntax.
/// `qualified` is set when the object being declared is itself a const pointee.
fn declare(ty: &Ty, declarator: &str, qualified: bool) -> Result<String, HeaderError> {
    match ty {
        Ty::Prim(name) => Ok(base(name, declarator, qualified)),
        Ty::Named(name) => Ok(base(name, declarator, qualified)),
        Ty::Ptr { is_const, to } => {
            let inner = if qualified {
                format!("*const {declarator}")
            } else {
                format!("*{declarator}")
            };
            declare(to, &inner, *is_const)
        }
        Ty::Array(inner, length) => declare(inner, &format!("{declarator}[{length}]"), qualified),
        Ty::FnPtr { .. } => contract(
            "a function pointer must be declared through a `pub type` alias, which the header \
             writes as a typedef"
                .to_owned(),
        ),
    }
}

fn base(name: &str, declarator: &str, qualified: bool) -> String {
    let constness = if qualified { "const " } else { "" };
    format!("{constness}{name} {declarator}")
}

fn write_function(out: &mut String, f: &Function) -> Result<(), HeaderError> {
    write_docs(out, &f.docs, "");
    let head = format!("{}(", declare_return(f.ret.as_ref(), &f.name)?);
    let args: Result<Vec<_>, _> = f
        .args
        .iter()
        .map(|(name, ty)| declare(ty, &c_name(name), false))
        .collect();
    let args = args?;
    let single = format!(
        "{head}{});",
        if args.is_empty() {
            "void".to_owned()
        } else {
            args.join(", ")
        }
    );
    if single.len() <= LINE_LENGTH || args.len() < 2 {
        out.push_str(&single);
    } else {
        let indent = " ".repeat(head.chars().count());
        out.push_str(&head);
        out.push_str(&args.join(&format!(",\n{indent}")));
        out.push_str(");");
    }
    out.push_str("\n\n");
    Ok(())
}

/// Compares the generated and the committed header and names the first line that
/// differs, with both versions of it.
///
/// # Errors
///
/// Returns the human-readable description of the first difference.
pub(crate) fn compare(generated: &str, committed: &str, name: &str) -> Result<(), String> {
    if generated == committed {
        return Ok(());
    }
    let mut want = generated.lines();
    let mut have = committed.lines();
    let mut line = 0_usize;
    loop {
        line += 1;
        match (want.next(), have.next()) {
            (Some(a), Some(b)) if a == b => {}
            (a, b) => {
                let show = |text: Option<&str>| {
                    text.map_or_else(|| "<end of file>".to_owned(), |t| format!("{t:?}"))
                };
                return Err(format!(
                    "{name} does not match the header generated from crates/rdf-capi/src; first \
                     difference at line {line}:\n  committed: {}\n  generated: {}\nregenerate it \
                     with `purrdf-capi-bundle header --write` (`make capi-header`) and review the \
                     ABI change",
                    show(b),
                    show(a),
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: &str = r#"
        /// Version of the thing.
        pub const THING_VERSION: u32 = 3;

        /// How a thing ends.
        #[repr(i32)]
        pub enum Ending {
            /// It stops.
            Stop = 0,
            /// It loops.
            LoopForever = 1 << 1,
        }

        /// Layout shared with C.
        #[repr(C)]
        pub struct Pair {
            /// The first.
            pub first: u32,
            /// The second.
            pub second: *const u8,
        }

        /// An opaque handle.
        pub struct Thing(u8);

        /// Open a thing.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn thing_open(pair: *const Pair, out: *mut *mut Thing, class: *const std::os::raw::c_char) -> i32 { 0 }
    "#;

    fn header(source: &str, order: &[&str]) -> Result<String, HeaderError> {
        let items = rust_source::parse("lib.rs", source)?;
        emit(&items, "1.2.3", order)
    }

    /// Protects the contract that a drifted parameter type or struct field changes
    /// the generated header, and that an unchanged source reproduces it.
    #[test]
    fn a_drifted_signature_or_layout_is_reported_at_its_line() {
        let committed = header(SOURCE, &["Ending"]).expect("the baseline source generates");
        assert!(committed.contains("PURRDF_MAJOR 1"));
        assert!(committed.contains("ENDING_LOOP_FOREVER = (1 << 1),"));
        assert!(committed.contains("const char *class_"));
        assert_eq!(compare(&committed, &committed, "h"), Ok(()));

        let parameter = SOURCE.replace("pair: *const Pair", "pair: *mut Pair");
        let drifted = header(&parameter, &["Ending"]).expect("the drifted source generates");
        let message = compare(&drifted, &committed, "h").expect_err("a changed pointer drifts");
        assert!(message.contains("first difference at line"), "{message}");
        assert!(message.contains("Pair *pair"), "{message}");

        let field = SOURCE.replace("pub first: u32", "pub first: u64");
        let drifted = header(&field, &["Ending"]).expect("the drifted source generates");
        let message = compare(&drifted, &committed, "h").expect_err("a changed field drifts");
        assert!(message.contains("uint64_t first;"), "{message}");
    }

    /// Protects the refusal of an exported enum the generator does not place and of
    /// a type no source declares, so neither is silently left out of the header.
    #[test]
    fn an_unplaced_enum_and_an_undeclared_type_are_refused() {
        let error = header(SOURCE, &[]).expect_err("an enum outside the order is refused");
        assert!(error.to_string().contains("Ending"), "{error}");
        let undeclared = SOURCE.replace("*const Pair", "*const Missing");
        let error = header(&undeclared, &["Ending"]).expect_err("an unknown type is refused");
        assert!(error.to_string().contains("Missing"), "{error}");
    }

    /// Protects against an export the reader cannot see: a `no_mangle` function
    /// inside an inline module must fail the read, not vanish from the header.
    #[test]
    fn an_export_in_an_inline_module_is_refused() {
        let hidden = r#"mod inner { #[unsafe(no_mangle)] pub unsafe extern "C" fn hidden() {} }"#;
        let error = rust_source::parse("lib.rs", hidden).expect_err("a hidden export is refused");
        assert!(error.message.contains("no_mangle"), "{error}");
    }
}
