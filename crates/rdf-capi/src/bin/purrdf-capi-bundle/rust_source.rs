// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! A reader for the subset of Rust that `crates/rdf-capi/src` uses to declare its
//! C ABI.
//!
//! The reader is hand-written instead of built on a general Rust parser. The
//! header contract needs six kinds of item at module level and nothing inside a
//! function body: `pub const` integers, `#[repr(C)]` structs, opaque handle
//! structs, `#[repr(i32)]` or `#[repr(u32)]` enums, `pub type` aliases of a
//! nullable C function pointer, and `#[no_mangle] pub unsafe extern "C" fn`
//! exports. A lexer that keeps outer doc comments and drops every other comment
//! reads that subset exactly, adds no dependency edge to the C distribution tool
//! and fails closed: a construct outside the subset is a [`SourceError`] naming
//! the file and line, never a silently omitted declaration. Function bodies,
//! `impl` blocks, tests and macro definitions are skipped by bracket matching, and
//! the count of `no_mangle` attributes in each file must equal the number of exports
//! the reader found, so an export hidden inside a construct the reader skips is
//! refused.

use std::fmt;

/// A failure to read a source file, with the place it happened.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct SourceError {
    /// The file label given to the reader.
    pub(crate) file: String,
    /// The one-based line of the offending token.
    pub(crate) line: usize,
    /// What is wrong.
    pub(crate) kind: SourceErrorKind,
}

/// Why a source file cannot be read.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SourceErrorKind {
    /// A `/** ... */` block doc comment.
    BlockDocComment,
    /// A `/* ... */` comment with no end.
    UnterminatedBlockComment,
    /// A string literal with no closing quote.
    UnterminatedString,
    /// A raw string literal with no closing delimiter.
    UnterminatedRawString,
    /// The `no_mangle` attributes of a file do not match the exports read.
    ExportCount { marked: usize, read: usize },
    /// A token the grammar needs is missing.
    Expected { what: String },
    /// A bracket group never closes.
    UnbalancedBrackets,
    /// A `no_mangle` item that is not a `pub extern "C" fn`.
    ExportShape,
    /// A generic item, which has no C spelling.
    Generic { item: &'static str, name: String },
    /// A constant that is not of a primitive type.
    ConstantType { name: String },
    /// A constant that is not one integer literal.
    ConstantValue { name: String },
    /// A `#[repr(C)]` struct without named fields.
    NamedFields { name: String },
    /// A field of a `#[repr(C)]` struct that is not `pub`.
    PrivateField { name: String },
    /// A representation other than plain `#[repr(C)]` on a struct.
    UnsupportedRepr { name: String },
    /// An enum without `#[repr(i32)]` or `#[repr(u32)]`.
    EnumRepr { name: String },
    /// An enum variant without an explicit discriminant.
    MissingDiscriminant { name: String, variant: String },
    /// A discriminant that is not an integer literal or `a << b`.
    DiscriminantForm,
    /// A left shift whose left operand is negative.
    NegativeShift,
    /// An integer literal the header cannot spell with the same value.
    IntegerLiteral { text: String },
    /// An export without a body.
    ExportBody { name: String },
    /// A raw pointer that is neither `*const` nor `*mut`.
    RawPointer,
    /// An array length that is neither a literal nor a constant name.
    ArrayLength,
    /// An `Option` around something other than a C function pointer.
    OptionTarget,
    /// A generic type, which has no C spelling.
    GenericType { name: String },
    /// A function pointer that is not `extern "C"`.
    FnPointerAbi,
    /// A conditional-compilation attribute other than `cfg(test)`.
    UnsupportedCfg { attribute: String },
}

impl fmt::Display for SourceErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BlockDocComment => {
                f.write_str("block doc comments are not read; use `///` lines")
            }
            Self::UnterminatedBlockComment => f.write_str("unterminated block comment"),
            Self::UnterminatedString => f.write_str("unterminated string literal"),
            Self::UnterminatedRawString => f.write_str("unterminated raw string literal"),
            Self::ExportCount { marked, read } => write!(
                f,
                "{marked} `no_mangle` attributes but {read} exported functions were read; an \
                 export must be a module-level `pub unsafe extern \"C\" fn` outside `cfg(test)`"
            ),
            Self::Expected { what } => write!(f, "expected {what}"),
            Self::UnbalancedBrackets => f.write_str("unbalanced brackets"),
            Self::ExportShape => f.write_str("a `no_mangle` export must be `pub extern \"C\" fn`"),
            Self::Generic { item, name } => write!(f, "{item} {name} must not be generic"),
            Self::ConstantType { name } => {
                write!(f, "constant {name} must have a primitive type")
            }
            Self::ConstantValue { name } => {
                write!(f, "constant {name} must be one integer literal")
            }
            Self::NamedFields { name } => {
                write!(f, "#[repr(C)] struct {name} must have named fields")
            }
            Self::PrivateField { name } => write!(
                f,
                "field of #[repr(C)] struct {name} must be `pub`: the C layout carries every field"
            ),
            Self::UnsupportedRepr { name } => write!(
                f,
                "struct {name} must be plain `#[repr(C)]` or carry no `repr`: the header cannot \
                 spell any other layout"
            ),
            Self::EnumRepr { name } => write!(
                f,
                "enum {name} needs `#[repr(i32)]` or `#[repr(u32)]` to be part of the C ABI"
            ),
            Self::MissingDiscriminant { name, variant } => {
                write!(f, "variant {name}::{variant} must state its discriminant")
            }
            Self::DiscriminantForm => {
                f.write_str("a discriminant must be an integer literal or `a << b`")
            }
            Self::NegativeShift => f.write_str(
                "a negative value cannot be shifted: left shift of a negative value is not \
                 defined in C before C23",
            ),
            Self::IntegerLiteral { text } => write!(
                f,
                "the integer literal `{text}` has no C spelling of the same value; write a \
                 decimal or hexadecimal literal that fits 64 bits, with an optional integer suffix"
            ),
            Self::ExportBody { name } => write!(f, "export {name} must have a body"),
            Self::RawPointer => f.write_str("a raw pointer must be `*const` or `*mut`"),
            Self::ArrayLength => {
                f.write_str("an array length must be a literal or a constant name")
            }
            Self::OptionTarget => {
                f.write_str("`Option` is supported only around a C function pointer")
            }
            Self::GenericType { name } => write!(f, "generic type {name} has no C spelling"),
            Self::FnPointerAbi => f.write_str("a function pointer must be `extern \"C\"`"),
            Self::UnsupportedCfg { attribute } => write!(
                f,
                "`{attribute}` changes what the library ships, and the reader evaluates only \
                 `cfg(test)`; remove the condition or move the item out of the C ABI"
            ),
        }
    }
}

impl thin_rust_error::StructuredError for SourceErrorKind {
    thin_rust_error::error_visit! {
        BlockDocComment => "block-doc-comment" {},
        UnterminatedBlockComment => "unterminated-block-comment" {},
        UnterminatedString => "unterminated-string" {},
        UnterminatedRawString => "unterminated-raw-string" {},
        ExportCount { marked, read } => "export-count" {
            "marked" => Unsigned(*marked as u128),
            "read" => Unsigned(*read as u128),
        },
        Expected { what } => "expected" { "what" => Text(what) },
        UnbalancedBrackets => "unbalanced-brackets" {},
        ExportShape => "export-shape" {},
        Generic { item, name } => "generic-item" {
            "item" => Code(item),
            "name" => Text(name),
        },
        ConstantType { name } => "constant-type" { "name" => Text(name) },
        ConstantValue { name } => "constant-value" { "name" => Text(name) },
        NamedFields { name } => "named-fields" { "name" => Text(name) },
        PrivateField { name } => "private-field" { "name" => Text(name) },
        UnsupportedRepr { name } => "unsupported-repr" { "name" => Text(name) },
        EnumRepr { name } => "enum-repr" { "name" => Text(name) },
        MissingDiscriminant { name, variant } => "missing-discriminant" {
            "name" => Text(name),
            "variant" => Text(variant),
        },
        DiscriminantForm => "discriminant-form" {},
        NegativeShift => "negative-shift" {},
        IntegerLiteral { text } => "integer-literal" { "text" => Text(text) },
        ExportBody { name } => "export-body" { "name" => Text(name) },
        RawPointer => "raw-pointer" {},
        ArrayLength => "array-length" {},
        OptionTarget => "option-target" {},
        GenericType { name } => "generic-type" { "name" => Text(name) },
        FnPointerAbi => "fn-pointer-abi" {},
        UnsupportedCfg { attribute } => "unsupported-cfg" { "attribute" => Text(attribute) },
    }
}

impl thin_rust_error::StructuredError for SourceError {
    thin_rust_error::error_visit! {
        @record self { file, line, kind } => "source" {
            "file" => Text(&self.file),
            "line" => Unsigned(self.line as u128),
            "kind" => Cause(&self.kind),
        }
    }
}

impl fmt::Display for SourceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}: {}", self.file, self.line, self.kind)
    }
}

impl std::error::Error for SourceError {}

/// A lexical token, comments removed except outer doc comments.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Tok {
    Ident(String),
    Lit(String),
    Str(String),
    Punct(char),
    /// The text after the three slashes of one `///` line.
    Doc(String),
}

#[derive(Clone, Debug)]
struct Token {
    tok: Tok,
    line: usize,
}

/// A Rust type, reduced to what a C declaration can express.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Ty {
    /// A primitive, spelled as its C name (`uint32_t`, `size_t`, `char`, `void`...).
    Prim(&'static str),
    /// A pointer; `is_const` says the pointee is const (`*const T`).
    Ptr { is_const: bool, to: Box<Self> },
    /// A type declared by this crate, by name.
    Named(String),
    /// A fixed-size array; the length is one token: a literal or a constant name.
    Array(Box<Self>, String),
    /// A nullable C function pointer.
    FnPtr {
        args: Vec<(String, Self)>,
        ret: Option<Box<Self>>,
    },
}

/// One field of a `#[repr(C)]` struct.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Field {
    pub(crate) docs: Vec<String>,
    pub(crate) name: String,
    pub(crate) ty: Ty,
}

/// A struct. `fields` is `None` for an opaque handle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Struct {
    pub(crate) docs: Vec<String>,
    pub(crate) name: String,
    pub(crate) fields: Option<Vec<Field>>,
}

/// One variant of an enum, with its discriminant spelled as C.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Variant {
    pub(crate) docs: Vec<String>,
    pub(crate) name: String,
    pub(crate) value: String,
}

/// A fieldless enum with an explicit integer representation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Enum {
    pub(crate) docs: Vec<String>,
    pub(crate) name: String,
    /// The C integer type of the representation (`int32_t` or `uint32_t`).
    pub(crate) repr: &'static str,
    pub(crate) variants: Vec<Variant>,
}

/// A `pub type` alias.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Alias {
    pub(crate) docs: Vec<String>,
    pub(crate) name: String,
    pub(crate) ty: Ty,
}

/// A `pub const` integer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Const {
    pub(crate) docs: Vec<String>,
    pub(crate) name: String,
    pub(crate) value: String,
}

/// An exported `extern "C"` function.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Function {
    pub(crate) docs: Vec<String>,
    pub(crate) name: String,
    pub(crate) args: Vec<(String, Ty)>,
    pub(crate) ret: Option<Ty>,
}

/// A module-level item the C header can carry, or a module to read next.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Item {
    Const(Const),
    Struct(Struct),
    Enum(Enum),
    Alias(Alias),
    Function(Function),
    /// `mod name;` declared without a body; the file holds it.
    Module(String),
}

/// Reads the items of one source file. `file` labels errors.
///
/// # Errors
///
/// Returns a [`SourceError`] for a construct outside the supported subset, a
/// lexical error, or a `no_mangle` token that does not introduce an exported
/// function the reader understood.
pub(crate) fn parse(file: &str, source: &str) -> Result<Vec<Item>, SourceError> {
    let tokens = lex(file, source)?;
    let mut reader = Reader {
        file,
        tokens,
        at: 0,
        exports: 0,
    };
    let mut items = Vec::new();
    while !reader.eof() {
        reader.item(&mut items)?;
    }
    let marked = count_no_mangle(&reader.tokens);
    if marked != reader.exports {
        return Err(SourceError {
            file: file.to_owned(),
            line: 1,
            kind: SourceErrorKind::ExportCount {
                marked,
                read: reader.exports,
            },
        });
    }
    Ok(items)
}

/// Counts the attributes that name `no_mangle`, in the whole token stream: the
/// plain, `unsafe(..)` and `cfg_attr(..)` forms alike, wherever they stand.
fn count_no_mangle(tokens: &[Token]) -> usize {
    let mut count = 0;
    let mut at = 0;
    while at < tokens.len() {
        if tokens[at].tok != Tok::Punct('#') {
            at += 1;
            continue;
        }
        at += 1;
        if tokens.get(at).map(|t| &t.tok) == Some(&Tok::Punct('!')) {
            at += 1;
        }
        if tokens.get(at).map(|t| &t.tok) != Some(&Tok::Punct('[')) {
            continue;
        }
        let mut depth = 0_usize;
        let mut named = false;
        while let Some(token) = tokens.get(at) {
            match &token.tok {
                Tok::Punct('(' | '[' | '{') => depth += 1,
                Tok::Punct(')' | ']' | '}') => depth = depth.saturating_sub(1),
                Tok::Ident(word) if word == "no_mangle" => named = true,
                _ => {}
            }
            at += 1;
            if depth == 0 {
                break;
            }
        }
        count += usize::from(named);
    }
    count
}

fn lex(file: &str, source: &str) -> Result<Vec<Token>, SourceError> {
    let chars: Vec<char> = source.chars().collect();
    let mut tokens = Vec::new();
    let mut at = 0;
    let mut line = 1;
    let fail = |line: usize, kind: SourceErrorKind| SourceError {
        file: file.to_owned(),
        line,
        kind,
    };
    while at < chars.len() {
        let c = chars[at];
        if c == '\n' {
            line += 1;
            at += 1;
        } else if c.is_whitespace() {
            at += 1;
        } else if c == '/' && chars.get(at + 1) == Some(&'/') {
            let start = at;
            while at < chars.len() && chars[at] != '\n' {
                at += 1;
            }
            let text: String = chars[start..at].iter().collect();
            if text.starts_with("///") && !text.starts_with("////") {
                tokens.push(Token {
                    tok: Tok::Doc(text[3..].to_owned()),
                    line,
                });
            }
        } else if c == '/' && chars.get(at + 1) == Some(&'*') {
            if chars.get(at + 2) == Some(&'*') && chars.get(at + 3) != Some(&'*') {
                return Err(fail(line, SourceErrorKind::BlockDocComment));
            }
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
                    if chars[at] == '\n' {
                        line += 1;
                    }
                    at += 1;
                }
            }
            if depth != 0 {
                return Err(fail(line, SourceErrorKind::UnterminatedBlockComment));
            }
        } else if c == '"' {
            let start_line = line;
            at += 1;
            let mut text = String::new();
            while at < chars.len() && chars[at] != '"' {
                if chars[at] == '\\' {
                    at += 1;
                }
                if let Some(&next) = chars.get(at) {
                    if next == '\n' {
                        line += 1;
                    }
                    text.push(next);
                }
                at += 1;
            }
            if at >= chars.len() {
                return Err(fail(start_line, SourceErrorKind::UnterminatedString));
            }
            at += 1;
            tokens.push(Token {
                tok: Tok::Str(text),
                line: start_line,
            });
        } else if matches!(c, 'r' | 'b')
            && let Some((hashes, open)) = raw_string_start(&chars, at)
        {
            let start_line = line;
            at = open;
            let mut text = String::new();
            loop {
                let Some(&next) = chars.get(at) else {
                    return Err(fail(start_line, SourceErrorKind::UnterminatedRawString));
                };
                if next == '"'
                    && chars[at + 1..].iter().take(hashes).all(|&h| h == '#')
                    && chars.len() >= at + 1 + hashes
                {
                    at += 1 + hashes;
                    break;
                }
                if next == '\n' {
                    line += 1;
                }
                text.push(next);
                at += 1;
            }
            tokens.push(Token {
                tok: Tok::Str(text),
                line: start_line,
            });
        } else if c == 'b' && chars.get(at + 1) == Some(&'"') {
            // A byte string: lexed as the string that follows its prefix.
            at += 1;
        } else if c == '\'' {
            // A character literal is dropped; a lifetime keeps no token either.
            if chars.get(at + 1) == Some(&'\\') {
                // Skip the quote, the backslash and the escaped character, which
                // may itself be a quote or a backslash, then read to the closing quote.
                at += 3;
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
            let word: String = chars[start..at].iter().collect();
            let tok = if c.is_ascii_digit() {
                Tok::Lit(word)
            } else {
                Tok::Ident(word)
            };
            tokens.push(Token { tok, line });
        } else {
            tokens.push(Token {
                tok: Tok::Punct(c),
                line,
            });
            at += 1;
        }
    }
    Ok(tokens)
}

/// Returns the hash count and the index after the opening quote when a raw
/// string literal (`r"`, `r#"`, `br"`) begins at `at`.
fn raw_string_start(chars: &[char], at: usize) -> Option<(usize, usize)> {
    let mut i = at;
    if chars[i] == 'b' {
        i += 1;
    }
    if chars.get(i) != Some(&'r') {
        return None;
    }
    i += 1;
    let hashes = chars[i..].iter().take_while(|&&c| c == '#').count();
    (chars.get(i + hashes) == Some(&'"')).then_some((hashes, i + hashes + 1))
}

struct Reader<'a> {
    file: &'a str,
    tokens: Vec<Token>,
    at: usize,
    exports: usize,
}

/// Attributes and doc lines collected in front of an item.
#[derive(Default)]
struct Prefix {
    docs: Vec<String>,
    attrs: Vec<Vec<Tok>>,
}

/// An attribute body spelled as source text.
fn render_attribute(attr: &[Tok]) -> String {
    let mut text = String::new();
    for tok in attr {
        match tok {
            Tok::Ident(w) | Tok::Lit(w) => {
                if text.ends_with(|c: char| c.is_alphanumeric() || c == '_') {
                    text.push(' ');
                }
                text.push_str(w);
            }
            Tok::Str(w) => {
                text.push('"');
                text.push_str(w);
                text.push('"');
            }
            Tok::Punct(c) => text.push(*c),
            Tok::Doc(_) => {}
        }
    }
    text
}

impl Prefix {
    fn has_ident(&self, name: &str) -> bool {
        self.attrs
            .iter()
            .any(|a| a.iter().any(|t| *t == Tok::Ident(name.to_owned())))
    }

    /// Whether the item is `#[cfg(test)]` and so not part of the shipped library.
    ///
    /// # Errors
    ///
    /// Returns the text of any other `cfg` or `cfg_attr` attribute: the shipped
    /// declarations depend on it, and the reader does not evaluate it.
    fn is_test_only(&self) -> Result<bool, String> {
        let mut test_only = false;
        for attr in self.conditional() {
            if let [
                Tok::Ident(cfg),
                Tok::Punct('('),
                Tok::Ident(test),
                Tok::Punct(')'),
            ] = attr.as_slice()
                && cfg == "cfg"
                && test == "test"
            {
                test_only = true;
            } else {
                return Err(render_attribute(attr));
            }
        }
        Ok(test_only)
    }

    /// The `cfg` and `cfg_attr` attributes.
    fn conditional(&self) -> impl Iterator<Item = &Vec<Tok>> {
        self.attrs
            .iter()
            .filter(|a| matches!(a.first(), Some(Tok::Ident(w)) if w == "cfg" || w == "cfg_attr"))
    }

    /// The text of the first conditional attribute, for a position that has no
    /// way to leave its declaration out.
    fn first_conditional(&self) -> Option<String> {
        self.conditional().next().map(|a| render_attribute(a))
    }

    /// The `#[repr(..)]` attributes.
    fn reprs(&self) -> impl Iterator<Item = &Vec<Tok>> {
        self.attrs
            .iter()
            .filter(|a| a.first() == Some(&Tok::Ident("repr".to_owned())))
    }

    /// Whether the struct is exactly `#[repr(C)]`, or carries no `repr` at all.
    ///
    /// # Errors
    ///
    /// Returns `()` for any other representation, such as `align`, `packed` or
    /// `transparent`, which the emitted C struct would not reproduce.
    fn plain_repr_c(&self) -> Result<bool, ()> {
        let mut plain = false;
        for attr in self.reprs() {
            if let [
                Tok::Ident(_),
                Tok::Punct('('),
                Tok::Ident(c),
                Tok::Punct(')'),
            ] = attr.as_slice()
                && c == "C"
            {
                plain = true;
            } else {
                return Err(());
            }
        }
        Ok(plain)
    }

    /// The integer representation named by `#[repr(...)]`, other than `C`.
    fn repr_int(&self) -> Option<&'static str> {
        self.reprs().flatten().find_map(|t| match t {
            Tok::Ident(w) if w == "i32" => Some("int32_t"),
            Tok::Ident(w) if w == "u32" => Some("uint32_t"),
            _ => None,
        })
    }
}

impl Reader<'_> {
    fn eof(&self) -> bool {
        self.at >= self.tokens.len()
    }

    fn peek(&self, ahead: usize) -> Option<&Tok> {
        self.tokens.get(self.at + ahead).map(|t| &t.tok)
    }

    fn line(&self) -> usize {
        self.tokens
            .get(self.at)
            .or_else(|| self.tokens.last())
            .map_or(1, |t| t.line)
    }

    fn error<T>(&self, kind: SourceErrorKind) -> Result<T, SourceError> {
        Err(SourceError {
            file: self.file.to_owned(),
            line: self.line(),
            kind,
        })
    }

    fn expected<T>(&self, what: impl Into<String>) -> Result<T, SourceError> {
        self.error(SourceErrorKind::Expected { what: what.into() })
    }

    fn is_ident(&self, ahead: usize, word: &str) -> bool {
        matches!(self.peek(ahead), Some(Tok::Ident(w)) if w == word)
    }

    fn is_punct(&self, ahead: usize, mark: char) -> bool {
        self.peek(ahead) == Some(&Tok::Punct(mark))
    }

    fn eat_punct(&mut self, mark: char) -> bool {
        let found = self.is_punct(0, mark);
        if found {
            self.at += 1;
        }
        found
    }

    fn eat_ident(&mut self, word: &str) -> bool {
        let found = self.is_ident(0, word);
        if found {
            self.at += 1;
        }
        found
    }

    fn expect_punct(&mut self, mark: char) -> Result<(), SourceError> {
        if self.eat_punct(mark) {
            Ok(())
        } else {
            self.expected(format!("`{mark}`"))
        }
    }

    fn ident(&mut self) -> Result<String, SourceError> {
        if let Some(Tok::Ident(word)) = self.peek(0) {
            let word = word.clone();
            self.at += 1;
            Ok(word)
        } else {
            self.expected("an identifier")
        }
    }

    /// Skips one balanced bracket group starting at an opening bracket.
    fn skip_group(&mut self) -> Result<Vec<Tok>, SourceError> {
        let start = self.at;
        let mut depth = 0_usize;
        loop {
            match self.peek(0) {
                Some(Tok::Punct('(' | '[' | '{')) => depth += 1,
                Some(Tok::Punct(')' | ']' | '}')) => depth = depth.saturating_sub(1),
                Some(_) => {}
                None => return self.error(SourceErrorKind::UnbalancedBrackets),
            }
            self.at += 1;
            if depth == 0 {
                break;
            }
        }
        Ok(self.tokens[start + 1..self.at - 1]
            .iter()
            .map(|t| t.tok.clone())
            .collect())
    }

    fn prefix(&mut self) -> Result<Prefix, SourceError> {
        let mut prefix = Prefix::default();
        loop {
            match self.peek(0) {
                Some(Tok::Doc(text)) => {
                    prefix.docs.push(text.clone());
                    self.at += 1;
                }
                Some(Tok::Punct('#')) => {
                    self.at += 1;
                    let inner = self.eat_punct('!');
                    if !self.is_punct(0, '[') {
                        return self.expected("`[` after `#`");
                    }
                    let body = self.skip_group()?;
                    if !inner {
                        prefix.attrs.push(body);
                    }
                }
                _ => return Ok(prefix),
            }
        }
    }

    /// Skips tokens of one item up to its end: a `;` at depth zero, or, when
    /// `block_ends` is set, the `}` that closes its first brace group.
    fn skip_item(&mut self, block_ends: bool) -> Result<(), SourceError> {
        let mut depth = 0_usize;
        loop {
            match self.peek(0) {
                None => return Ok(()),
                Some(Tok::Punct('(' | '[' | '{')) => depth += 1,
                Some(Tok::Punct(')' | ']')) => depth = depth.saturating_sub(1),
                Some(Tok::Punct('}')) => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 && block_ends {
                        self.at += 1;
                        return Ok(());
                    }
                }
                Some(Tok::Punct(';')) if depth == 0 => {
                    self.at += 1;
                    return Ok(());
                }
                Some(_) => {}
            }
            self.at += 1;
        }
    }

    /// Reads one module-level item, appending it when the header carries it.
    fn item(&mut self, items: &mut Vec<Item>) -> Result<(), SourceError> {
        let prefix = self.prefix()?;
        if self.eof() {
            return Ok(());
        }
        let skip = match prefix.is_test_only() {
            Ok(skip) => skip,
            Err(attribute) => return self.error(SourceErrorKind::UnsupportedCfg { attribute }),
        };
        let mut public = self.eat_ident("pub");
        if public && self.is_punct(0, '(') {
            self.skip_group()?;
            public = false;
        }
        let start = self.at;
        // Qualifiers before `fn`: `const`, `unsafe`, `extern "C"`, `async`.
        let mut look = 0;
        loop {
            if self.is_ident(look, "unsafe") || self.is_ident(look, "async") {
                look += 1;
            } else if self.is_ident(look, "extern") {
                look += 1;
                if matches!(self.peek(look), Some(Tok::Str(_))) {
                    look += 1;
                }
            } else if self.is_ident(look, "const")
                && (self.is_ident(look + 1, "fn")
                    || self.is_ident(look + 1, "unsafe")
                    || self.is_ident(look + 1, "extern"))
            {
                look += 1;
            } else {
                break;
            }
        }
        if self.is_ident(look, "fn") {
            let is_c = self.tokens[start..start + look]
                .iter()
                .any(|t| matches!(&t.tok, Tok::Str(s) if s == "C"));
            let exported = prefix.has_ident("no_mangle");
            if exported && !skip {
                if !(public && is_c) {
                    return self.error(SourceErrorKind::ExportShape);
                }
                self.at = start + look + 1;
                let function = self.function(prefix.docs)?;
                self.exports += 1;
                items.push(Item::Function(function));
            } else {
                self.skip_item(true)?;
            }
            return Ok(());
        }
        let keyword = match self.peek(0) {
            Some(Tok::Ident(word)) => word.clone(),
            _ => {
                self.skip_item(true)?;
                return Ok(());
            }
        };
        match keyword.as_str() {
            "const" | "static" | "type" | "use" => {
                if skip || !public || keyword == "static" || keyword == "use" {
                    self.skip_item(false)?;
                    return Ok(());
                }
                self.at += 1;
                let item = if keyword == "const" {
                    Item::Const(self.constant(prefix.docs)?)
                } else {
                    Item::Alias(self.alias(prefix.docs)?)
                };
                items.push(item);
            }
            "struct" if public && !skip => {
                self.at += 1;
                let item = self.structure(&prefix)?;
                items.push(Item::Struct(item));
            }
            "enum" if public && !skip => {
                self.at += 1;
                let item = self.enumeration(&prefix)?;
                items.push(Item::Enum(item));
            }
            "mod" if !skip => {
                self.at += 1;
                let name = self.ident()?;
                if self.eat_punct(';') {
                    items.push(Item::Module(name));
                } else {
                    self.skip_item(true)?;
                }
            }
            _ => self.skip_item(true)?,
        }
        Ok(())
    }

    fn constant(&mut self, docs: Vec<String>) -> Result<Const, SourceError> {
        let name = self.ident()?;
        self.expect_punct(':')?;
        let ty = self.ty()?;
        if !matches!(ty, Ty::Prim(_)) {
            return self.error(SourceErrorKind::ConstantType { name });
        }
        self.expect_punct('=')?;
        let Some(Tok::Lit(text)) = self.peek(0).cloned() else {
            return self.error(SourceErrorKind::ConstantValue { name });
        };
        let value = self.integer(&text)?;
        self.at += 1;
        self.expect_punct(';')?;
        Ok(Const { docs, name, value })
    }

    fn alias(&mut self, docs: Vec<String>) -> Result<Alias, SourceError> {
        let name = self.ident()?;
        if self.is_punct(0, '<') {
            return self.error(SourceErrorKind::Generic {
                item: "type alias",
                name,
            });
        }
        self.expect_punct('=')?;
        let ty = self.ty()?;
        self.expect_punct(';')?;
        Ok(Alias { docs, name, ty })
    }

    fn structure(&mut self, prefix: &Prefix) -> Result<Struct, SourceError> {
        let name = self.ident()?;
        if self.is_punct(0, '<') {
            return self.error(SourceErrorKind::Generic {
                item: "struct",
                name,
            });
        }
        let Ok(repr_c) = prefix.plain_repr_c() else {
            return self.error(SourceErrorKind::UnsupportedRepr { name });
        };
        if !repr_c {
            self.skip_item(true)?;
            return Ok(Struct {
                docs: prefix.docs.clone(),
                name,
                fields: None,
            });
        }
        if !self.is_punct(0, '{') {
            return self.error(SourceErrorKind::NamedFields { name });
        }
        self.at += 1;
        let mut fields = Vec::new();
        while !self.eat_punct('}') {
            let field = self.prefix()?;
            if let Some(attribute) = field.first_conditional() {
                return self.error(SourceErrorKind::UnsupportedCfg { attribute });
            }
            if !self.eat_ident("pub") {
                return self.error(SourceErrorKind::PrivateField { name });
            }
            let field_name = self.ident()?;
            self.expect_punct(':')?;
            let ty = self.ty()?;
            if !self.is_punct(0, '}') {
                self.expect_punct(',')?;
            }
            fields.push(Field {
                docs: field.docs,
                name: field_name,
                ty,
            });
        }
        Ok(Struct {
            docs: prefix.docs.clone(),
            name,
            fields: Some(fields),
        })
    }

    fn enumeration(&mut self, prefix: &Prefix) -> Result<Enum, SourceError> {
        let name = self.ident()?;
        let Some(repr) = prefix.repr_int() else {
            return self.error(SourceErrorKind::EnumRepr { name });
        };
        self.expect_punct('{')?;
        let mut variants = Vec::new();
        while !self.eat_punct('}') {
            let variant = self.prefix()?;
            if let Some(attribute) = variant.first_conditional() {
                return self.error(SourceErrorKind::UnsupportedCfg { attribute });
            }
            let variant_name = self.ident()?;
            if !self.eat_punct('=') {
                return self.error(SourceErrorKind::MissingDiscriminant {
                    name,
                    variant: variant_name,
                });
            }
            let value = self.discriminant()?;
            if !self.is_punct(0, '}') {
                self.expect_punct(',')?;
            }
            variants.push(Variant {
                docs: variant.docs,
                name: variant_name,
                value,
            });
        }
        Ok(Enum {
            docs: prefix.docs.clone(),
            name,
            repr,
            variants,
        })
    }

    /// An integer, a negated integer or `a << b`, spelled as the C header spells it.
    fn discriminant(&mut self) -> Result<String, SourceError> {
        let negative = self.eat_punct('-');
        let Some(Tok::Lit(first)) = self.peek(0).cloned() else {
            return self.error(SourceErrorKind::DiscriminantForm);
        };
        let first = self.integer(&first)?;
        self.at += 1;
        if self.is_punct(0, '<') && self.is_punct(1, '<') {
            if negative {
                return self.error(SourceErrorKind::NegativeShift);
            }
            self.at += 2;
            let Some(Tok::Lit(second)) = self.peek(0).cloned() else {
                return self.expected("an integer literal after `<<`");
            };
            let second = self.integer(&second)?;
            self.at += 1;
            return Ok(format!("({first} << {second})"));
        }
        Ok(if negative { format!("-{first}") } else { first })
    }

    /// The C spelling of the Rust integer literal `text`, with the same value.
    ///
    /// A decimal literal is written as its value, so a leading zero never reads as
    /// octal; a hexadecimal literal keeps its digits; binary and octal literals
    /// are written in decimal. A type suffix is dropped. A value beyond 64 bits,
    /// a float and a malformed literal are refused.
    fn integer(&self, text: &str) -> Result<String, SourceError> {
        let refuse = || {
            self.error(SourceErrorKind::IntegerLiteral {
                text: text.to_owned(),
            })
        };
        let digits = text.replace('_', "");
        let (radix, body, prefix) = match digits.get(..2) {
            Some("0x") => (16, &digits[2..], "0x"),
            Some("0b") => (2, &digits[2..], ""),
            Some("0o") => (8, &digits[2..], ""),
            _ => (10, digits.as_str(), ""),
        };
        let end = body
            .find(|c: char| !c.is_digit(radix))
            .unwrap_or(body.len());
        let (number, suffix) = body.split_at(end);
        let suffix_ok = suffix.is_empty()
            || matches!(
                suffix,
                "u8" | "u16" | "u32" | "u64" | "usize" | "i8" | "i16" | "i32" | "i64" | "isize"
            );
        if number.is_empty() || !suffix_ok {
            return refuse();
        }
        let Ok(value) = u64::from_str_radix(number, radix) else {
            return refuse();
        };
        Ok(if radix == 16 {
            format!("{prefix}{number}")
        } else {
            value.to_string()
        })
    }

    fn function(&mut self, docs: Vec<String>) -> Result<Function, SourceError> {
        let name = self.ident()?;
        if self.is_punct(0, '<') {
            return self.error(SourceErrorKind::Generic {
                item: "export",
                name,
            });
        }
        self.expect_punct('(')?;
        let mut args = Vec::new();
        while !self.eat_punct(')') {
            self.eat_ident("mut");
            let arg = self.ident()?;
            self.expect_punct(':')?;
            let ty = self.ty()?;
            if !self.is_punct(0, ')') {
                self.expect_punct(',')?;
            }
            args.push((arg, ty));
        }
        let ret = self.return_type()?;
        if self.is_punct(0, '{') {
            self.skip_item(true)?;
        } else {
            return self.error(SourceErrorKind::ExportBody { name });
        }
        Ok(Function {
            docs,
            name,
            args,
            ret,
        })
    }

    fn return_type(&mut self) -> Result<Option<Ty>, SourceError> {
        if !(self.is_punct(0, '-') && self.is_punct(1, '>')) {
            return Ok(None);
        }
        self.at += 2;
        if self.is_punct(0, '(') && self.is_punct(1, ')') {
            self.at += 2;
            return Ok(None);
        }
        self.ty().map(Some)
    }

    fn ty(&mut self) -> Result<Ty, SourceError> {
        if self.eat_punct('*') {
            let is_const = if self.eat_ident("const") {
                true
            } else if self.eat_ident("mut") {
                false
            } else {
                return self.error(SourceErrorKind::RawPointer);
            };
            return Ok(Ty::Ptr {
                is_const,
                to: Box::new(self.ty()?),
            });
        }
        if self.eat_punct('[') {
            let inner = self.ty()?;
            self.expect_punct(';')?;
            let Some(Tok::Lit(len) | Tok::Ident(len)) = self.peek(0).cloned() else {
                return self.error(SourceErrorKind::ArrayLength);
            };
            let len = match self.peek(0) {
                Some(Tok::Lit(literal)) => self.integer(literal)?,
                _ => len,
            };
            self.at += 1;
            self.expect_punct(']')?;
            return Ok(Ty::Array(Box::new(inner), len));
        }
        if self.is_ident(0, "unsafe") || self.is_ident(0, "extern") || self.is_ident(0, "fn") {
            return self.fn_pointer();
        }
        let mut name = self.ident()?;
        while self.is_punct(0, ':') && self.is_punct(1, ':') {
            self.at += 2;
            name = self.ident()?;
        }
        if name == "Option" {
            self.expect_punct('<')?;
            let inner = self.ty()?;
            self.expect_punct('>')?;
            return match inner {
                Ty::FnPtr { .. } => Ok(inner),
                _ => self.error(SourceErrorKind::OptionTarget),
            };
        }
        if self.is_punct(0, '<') {
            return self.error(SourceErrorKind::GenericType { name });
        }
        Ok(primitive(&name).map_or(Ty::Named(name), Ty::Prim))
    }

    fn fn_pointer(&mut self) -> Result<Ty, SourceError> {
        self.eat_ident("unsafe");
        if self.eat_ident("extern") {
            match self.peek(0) {
                Some(Tok::Str(abi)) if abi == "C" => self.at += 1,
                _ => return self.error(SourceErrorKind::FnPointerAbi),
            }
        } else {
            return self.error(SourceErrorKind::FnPointerAbi);
        }
        if !self.eat_ident("fn") {
            return self.expected("`fn`");
        }
        self.expect_punct('(')?;
        let mut args = Vec::new();
        while !self.eat_punct(')') {
            let arg = self.ident()?;
            self.expect_punct(':')?;
            let ty = self.ty()?;
            if !self.is_punct(0, ')') {
                self.expect_punct(',')?;
            }
            args.push((arg, ty));
        }
        let ret = self.return_type()?.map(Box::new);
        Ok(Ty::FnPtr { args, ret })
    }
}

/// The C spelling of a Rust primitive or `std::os::raw` type.
fn primitive(name: &str) -> Option<&'static str> {
    Some(match name {
        "u8" => "uint8_t",
        "u16" => "uint16_t",
        "u32" => "uint32_t",
        "u64" => "uint64_t",
        "i8" => "int8_t",
        "i16" => "int16_t",
        "i32" => "int32_t",
        "i64" => "int64_t",
        "usize" => "size_t",
        "f32" => "float",
        "f64" => "double",
        "bool" => "bool",
        "c_char" => "char",
        "c_void" => "void",
        _ => return None,
    })
}
