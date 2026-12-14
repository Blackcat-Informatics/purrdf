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
    Contract(Contract),
}

/// How the sources fail to describe a consistent C ABI.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Contract {
    /// Two declarations of one kind share a name. `kind` is `type`, `function`
    /// or `constant`; every struct, enum and alias is one `type`, because they
    /// share the C namespace of typedef names.
    Duplicate { kind: &'static str, name: String },
    /// Source enums the generator does not place.
    UnplacedEnums { names: Vec<String> },
    /// A name in the enum order that no source declares.
    MissingEnum { name: String },
    /// An export or struct mentions a type the crate does not declare.
    UndeclaredType { user: String, name: String },
    /// A struct or alias that contains itself, which C cannot declare in one
    /// anonymous typedef.
    RecursiveType { name: String, user: String },
    /// An alias that is not a C function pointer.
    AliasTarget { name: String },
    /// A function pointer outside an alias.
    InlineFnPointer,
}

impl fmt::Display for Contract {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Duplicate { kind, name } => write!(f, "the {kind} name {name} is declared twice"),
            Self::UnplacedEnums { names } => write!(
                f,
                "the sources export enums the header generator does not place: {}; add them to \
                 ENUM_ORDER in crates/rdf-capi/src/bin/purrdf-capi-bundle/c_header.rs",
                names.join(", ")
            ),
            Self::MissingEnum { name } => {
                write!(f, "ENUM_ORDER names {name}, which no source declares")
            }
            Self::UndeclaredType { user, name } => write!(
                f,
                "{user} mentions the type {name}, which the crate does not declare as a public \
                 struct, enum or alias"
            ),
            Self::RecursiveType { name, user } => write!(
                f,
                "the type {name} contains itself (reached from {user}); a C typedef of an \
                 anonymous struct cannot name itself, so the header cannot declare it"
            ),
            Self::AliasTarget { name } => write!(
                f,
                "the alias {name} must name a C function pointer; no other alias has a C spelling"
            ),
            Self::InlineFnPointer => f.write_str(
                "a function pointer must be declared through a `pub type` alias, which the \
                 header writes as a typedef",
            ),
        }
    }
}

impl purrdf_hash::error::StructuredError for Contract {
    purrdf_hash::error_visit! {
        Duplicate { kind, name } => "duplicate-name" {
            "kind" => Code(kind),
            "name" => Text(name),
        },
        UnplacedEnums { names } => "unplaced-enums" {
            "names" => List(names.iter().map(|n| purrdf_hash::error::ErrorValue::Text(n))),
        },
        MissingEnum { name } => "missing-enum" { "name" => Text(name) },
        UndeclaredType { user, name } => "undeclared-type" {
            "user" => Text(user),
            "name" => Text(name),
        },
        RecursiveType { name, user } => "recursive-type" {
            "name" => Text(name),
            "user" => Text(user),
        },
        AliasTarget { name } => "alias-target" { "name" => Text(name) },
        InlineFnPointer => "inline-fn-pointer" {},
    }
}

impl purrdf_hash::error::StructuredError for HeaderError {
    purrdf_hash::error_visit! {
        Io { path, source } => "io" {
            "path" => Value(path.to_str().map_or(
                purrdf_hash::error::ErrorValue::Absent,
                purrdf_hash::error::ErrorValue::Text,
            )),
            "io_kind" => Value(purrdf_hash::error::io_error_kind_name(source.kind()).map_or(
                purrdf_hash::error::ErrorValue::Absent,
                purrdf_hash::error::ErrorValue::Code,
            )),
        },
        Source(error) => "source" { "error" => Cause(error) },
        Version(version) => "version" { "version" => Text(version) },
        Contract(contract) => "contract" { "contract" => Cause(contract) },
    }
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
            Self::Contract(contract) => contract.fmt(f),
        }
    }
}

impl std::error::Error for HeaderError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Source(error) => Some(error),
            Self::Contract(_) | Self::Version(_) => None,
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

fn contract<T>(violation: Contract) -> Result<T, HeaderError> {
    Err(HeaderError::Contract(violation))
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
    load_module(src_dir, src_dir, &src_dir.join("lib.rs"), &mut items)?;
    emit(&items, version, ENUM_ORDER)
}

/// Reads `file` and, for each `mod name;` in it, the module file that holds it.
///
/// `children` is the directory that holds the module files declared in `file`:
/// the source directory for `lib.rs`, the directory of a `mod.rs`, and the
/// directory named like the file for any other module file.
fn load_module(
    src_dir: &Path,
    children: &Path,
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
            let flat = children.join(format!("{name}.rs"));
            let nested = children.join(name).join("mod.rs");
            let (path, below) = if flat.is_file() {
                (flat, children.join(name))
            } else {
                (nested, children.join(name))
            };
            load_module(src_dir, &below, &path, out)?;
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
    let mut type_names = BTreeSet::new();
    for item in items {
        let name = match item {
            Item::Struct(s) => {
                structs.insert(s.name.clone(), s);
                Some((&s.name, !type_names.insert(s.name.as_str())))
            }
            Item::Enum(e) => {
                enums.insert(e.name.clone(), e);
                Some((&e.name, !type_names.insert(e.name.as_str())))
            }
            Item::Alias(a) => {
                aliases.insert(a.name.clone(), a);
                Some((&a.name, !type_names.insert(a.name.as_str())))
            }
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
            return contract(Contract::Duplicate {
                kind: "type",
                name: name.clone(),
            });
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
        active: BTreeSet::new(),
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

fn check_unique<'a>(
    names: impl Iterator<Item = &'a str>,
    kind: &'static str,
) -> Result<(), HeaderError> {
    let mut seen = BTreeSet::new();
    for name in names {
        if !seen.insert(name) {
            return contract(Contract::Duplicate {
                kind,
                name: name.to_owned(),
            });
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
        return contract(Contract::UnplacedEnums {
            names: missing.into_iter().map(str::to_owned).collect(),
        });
    }
    enum_order
        .iter()
        .map(|name| {
            enums.get(*name).copied().map_or_else(
                || {
                    contract(Contract::MissingEnum {
                        name: (*name).to_owned(),
                    })
                },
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
    /// The structs and aliases whose members are being visited.
    active: BTreeSet<&'a str>,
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
                    if self.active.contains(key.as_str()) {
                        return contract(Contract::RecursiveType {
                            name: name.clone(),
                            user: user.to_owned(),
                        });
                    }
                    if self.seen.insert(key.as_str()) {
                        match &s.fields {
                            None => {
                                self.opaque.insert(key.as_str());
                            }
                            Some(fields) => {
                                self.active.insert(key.as_str());
                                for field in fields {
                                    self.visit(&field.ty, user)?;
                                }
                                self.active.remove(key.as_str());
                                self.plain.push(Decl::Struct(s));
                            }
                        }
                    }
                    return Ok(());
                }
                if let Some((key, a)) = self.aliases.get_key_value(name) {
                    if self.active.contains(key.as_str()) {
                        return contract(Contract::RecursiveType {
                            name: name.clone(),
                            user: user.to_owned(),
                        });
                    }
                    if self.seen.insert(key.as_str()) {
                        self.active.insert(key.as_str());
                        self.visit(&a.ty, user)?;
                        self.active.remove(key.as_str());
                        self.plain.push(Decl::Alias(a));
                    }
                    return Ok(());
                }
                contract(Contract::UndeclaredType {
                    user: user.to_owned(),
                    name: name.clone(),
                })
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
        // `*/` would end the comment early; `*\/` keeps the text and the comment.
        out.push_str(&line.trim_end().replace("*/", "*\\/"));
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
        return contract(Contract::AliasTarget {
            name: a.name.clone(),
        });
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
            // `[]` binds tighter than `*`, so a pointer to an array is parenthesized.
            let inner = if matches!(**to, Ty::Array(..)) {
                format!("({inner})")
            } else {
                inner
            };
            declare(to, &inner, *is_const)
        }
        Ty::Array(inner, length) => declare(inner, &format!("{declarator}[{length}]"), qualified),
        Ty::FnPtr { .. } => contract(Contract::InlineFnPointer),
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
    // Each line keeps its terminator, so LF against CRLF and a missing final
    // newline are differences of their own line.
    let mut want = generated.split_inclusive('\n');
    let mut have = committed.split_inclusive('\n');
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
        assert!(error.to_string().contains("no_mangle"), "{error}");
    }

    fn refused(source: &str) -> String {
        header(source, &["Ending"])
            .expect_err("the source is refused")
            .to_string()
    }

    /// Protects the refusal of a struct layout, a conditional declaration and a
    /// literal the header would spell with another meaning, each against the
    /// neighbouring source that must still generate.
    #[test]
    fn declarations_the_header_cannot_reproduce_are_refused() {
        let aligned = SOURCE.replace("#[repr(C)]", "#[repr(C, align(16))]");
        assert!(refused(&aligned).contains("Pair"), "align is refused");
        let packed = SOURCE.replace("#[repr(C)]", "#[repr(C, packed)]");
        assert!(refused(&packed).contains("Pair"), "packed is refused");
        assert!(
            header(SOURCE, &["Ending"]).is_ok(),
            "plain repr(C) stays valid"
        );

        let conditional = SOURCE.replace(
            "pub first: u32",
            "#[cfg(target_pointer_width = \"64\")] pub first: u32",
        );
        assert!(refused(&conditional).contains("target_pointer_width"));
        let test_only = format!("#[cfg(test)] pub struct Hidden {{ pub x: u8 }}\n{SOURCE}");
        assert!(
            header(&test_only, &["Ending"]).is_ok(),
            "cfg(test) items are left out"
        );

        let negative = SOURCE.replace("1 << 1", "-1 << 1");
        assert!(refused(&negative).contains("negative"));
        let octal = SOURCE.replace("= 3;", "= 0o17;").replace("= 0,", "= 010,");
        let text = header(&octal, &["Ending"]).expect("octal spellings are rewritten");
        assert!(text.contains("#define THING_VERSION 15"), "{text}");
        assert!(text.contains("ENDING_STOP = 10,"), "{text}");
        let float = SOURCE.replace("= 3;", "= 1e3;");
        assert!(refused(&float).contains("1e3"));
        let suffixed = SOURCE.replace("= 3;", "= 0xFFu32;");
        let text = header(&suffixed, &["Ending"]).expect("a suffixed hex literal generates");
        assert!(text.contains("#define THING_VERSION 0xFF\n"), "{text}");
    }

    /// Protects the header text for names and declarators: a shared C name, a
    /// self-containing type, a pointer to an array and a doc line that holds `*/`.
    #[test]
    fn names_declarators_and_docs_stay_valid_c() {
        let clash = format!("{SOURCE}\npub type Pair = Option<unsafe extern \"C\" fn()>;");
        assert!(refused(&clash).contains("declared twice"));

        let recursive = SOURCE.replace("pub second: *const u8,", "pub second: *const Pair,");
        assert!(refused(&recursive).contains("contains itself"));

        let array = SOURCE.replace(
            "pub second: *const u8,",
            "pub second: *const [u8; 4], pub third: [*const u8; LIMIT],",
        );
        let text = header(&array, &["Ending"]).expect("array declarators generate");
        assert!(text.contains("const uint8_t (*second)[4];"), "{text}");
        assert!(text.contains("const uint8_t *third[LIMIT];"), "{text}");

        let docs = SOURCE.replace("/// The first.", "/// Closes */ early.");
        let text = header(&docs, &["Ending"]).expect("a doc line with a terminator generates");
        assert!(text.contains(" * Closes *\\/ early."), "{text}");
        assert!(!text.contains("Closes */"), "{text}");
    }

    /// Protects the comparison of line terminators: a CRLF file or a missing
    /// final newline is a difference, not a match.
    #[test]
    fn a_changed_line_terminator_is_a_difference() {
        assert_eq!(compare("a\nb\n", "a\nb\n", "h"), Ok(()));
        assert!(compare("a\nb\n", "a\r\nb\r\n", "h").is_err());
        let message = compare("a\nb\n", "a\nb", "h").expect_err("a missing newline differs");
        assert!(message.contains("line 2"), "{message}");
    }

    /// Protects the census of exports: the word as a plain identifier is not an
    /// attribute, an escaped quote does not hide the next literal, and an export
    /// in a conditional attribute is still counted.
    #[test]
    fn the_export_census_reads_attributes_and_character_literals() {
        let named = "pub const no_mangle: u8 = 1;";
        assert!(rust_source::parse("lib.rs", named).is_ok());
        let quote = "const Q: char = '\\''; #[unsafe(no_mangle)] pub unsafe extern \"C\" fn f() {}";
        let items = rust_source::parse("lib.rs", quote).expect("an escaped quote closes");
        assert_eq!(items.len(), 1);
        let hidden = "mod m { #[cfg_attr(all(), no_mangle)] pub extern \"C\" fn g() {} }";
        assert!(rust_source::parse("lib.rs", hidden).is_err());
    }
}
