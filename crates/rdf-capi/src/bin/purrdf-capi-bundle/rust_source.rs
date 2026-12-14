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
//! the count of `no_mangle` tokens in each file must equal the number of exports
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
    /// What is wrong, and what the file may use instead.
    pub(crate) message: String,
}

impl fmt::Display for SourceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}: {}", self.file, self.line, self.message)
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
    let marked = reader
        .tokens
        .iter()
        .filter(|t| t.tok == Tok::Ident("no_mangle".to_owned()))
        .count();
    if marked != reader.exports {
        return Err(SourceError {
            file: file.to_owned(),
            line: 1,
            message: format!(
                "{marked} `no_mangle` attributes but {} exported functions were read; an export \
                 must be a module-level `pub unsafe extern \"C\" fn` outside `cfg(test)`",
                reader.exports
            ),
        });
    }
    Ok(items)
}

fn lex(file: &str, source: &str) -> Result<Vec<Token>, SourceError> {
    let chars: Vec<char> = source.chars().collect();
    let mut tokens = Vec::new();
    let mut at = 0;
    let mut line = 1;
    let fail = |line: usize, message: &str| SourceError {
        file: file.to_owned(),
        line,
        message: message.to_owned(),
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
                return Err(fail(
                    line,
                    "block doc comments are not read; use `///` lines",
                ));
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
                return Err(fail(line, "unterminated block comment"));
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
                return Err(fail(start_line, "unterminated string literal"));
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
                    return Err(fail(start_line, "unterminated raw string literal"));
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

impl Prefix {
    fn has_ident(&self, name: &str) -> bool {
        self.attrs
            .iter()
            .any(|a| a.iter().any(|t| *t == Tok::Ident(name.to_owned())))
    }

    /// The `#[cfg(test)]` family: an item that is not part of the shipped library.
    fn is_test_only(&self) -> bool {
        self.attrs.iter().any(|a| {
            a.first() == Some(&Tok::Ident("cfg".to_owned()))
                && a.contains(&Tok::Ident("test".to_owned()))
        })
    }

    /// The integer representation named by `#[repr(...)]`, other than `C`.
    fn repr_int(&self) -> Option<&'static str> {
        self.attrs
            .iter()
            .filter(|a| a.first() == Some(&Tok::Ident("repr".to_owned())))
            .flatten()
            .find_map(|t| match t {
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

    fn error<T>(&self, message: impl Into<String>) -> Result<T, SourceError> {
        Err(SourceError {
            file: self.file.to_owned(),
            line: self.line(),
            message: message.into(),
        })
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
            self.error(format!("expected `{mark}`"))
        }
    }

    fn ident(&mut self) -> Result<String, SourceError> {
        if let Some(Tok::Ident(word)) = self.peek(0) {
            let word = word.clone();
            self.at += 1;
            Ok(word)
        } else {
            self.error("expected an identifier")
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
                None => return self.error("unbalanced brackets"),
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
                        return self.error("expected `[` after `#`");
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
        let skip = prefix.is_test_only();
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
                    return self.error("a `no_mangle` export must be `pub extern \"C\" fn`");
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
            return self.error(format!("constant {name} must have a primitive type"));
        }
        self.expect_punct('=')?;
        let Some(Tok::Lit(text)) = self.peek(0).cloned() else {
            return self.error(format!("constant {name} must be one integer literal"));
        };
        self.at += 1;
        self.expect_punct(';')?;
        Ok(Const {
            docs,
            name,
            value: text.replace('_', ""),
        })
    }

    fn alias(&mut self, docs: Vec<String>) -> Result<Alias, SourceError> {
        let name = self.ident()?;
        if self.is_punct(0, '<') {
            return self.error(format!("type alias {name} must not be generic"));
        }
        self.expect_punct('=')?;
        let ty = self.ty()?;
        self.expect_punct(';')?;
        Ok(Alias { docs, name, ty })
    }

    fn structure(&mut self, prefix: &Prefix) -> Result<Struct, SourceError> {
        let name = self.ident()?;
        if self.is_punct(0, '<') {
            return self.error(format!("struct {name} must not be generic"));
        }
        let repr_c = prefix.has_ident("repr");
        if !repr_c {
            self.skip_item(true)?;
            return Ok(Struct {
                docs: prefix.docs.clone(),
                name,
                fields: None,
            });
        }
        if !self.is_punct(0, '{') {
            return self.error(format!("#[repr(C)] struct {name} must have named fields"));
        }
        self.at += 1;
        let mut fields = Vec::new();
        while !self.eat_punct('}') {
            let field = self.prefix()?;
            if !self.eat_ident("pub") {
                return self.error(format!(
                    "field of #[repr(C)] struct {name} must be `pub`: the C layout carries every field"
                ));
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
            return self.error(format!(
                "enum {name} needs `#[repr(i32)]` or `#[repr(u32)]` to be part of the C ABI"
            ));
        };
        self.expect_punct('{')?;
        let mut variants = Vec::new();
        while !self.eat_punct('}') {
            let variant = self.prefix()?;
            let variant_name = self.ident()?;
            if !self.eat_punct('=') {
                return self.error(format!(
                    "variant {name}::{variant_name} must state its discriminant"
                ));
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
            return self.error("a discriminant must be an integer literal or `a << b`");
        };
        self.at += 1;
        let first = first.replace('_', "");
        if self.is_punct(0, '<') && self.is_punct(1, '<') {
            self.at += 2;
            let Some(Tok::Lit(second)) = self.peek(0).cloned() else {
                return self.error("expected an integer literal after `<<`");
            };
            self.at += 1;
            return Ok(format!("({first} << {})", second.replace('_', "")));
        }
        Ok(if negative { format!("-{first}") } else { first })
    }

    fn function(&mut self, docs: Vec<String>) -> Result<Function, SourceError> {
        let name = self.ident()?;
        if self.is_punct(0, '<') {
            return self.error(format!("export {name} must not be generic"));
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
            return self.error(format!("export {name} must have a body"));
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
                return self.error("a raw pointer must be `*const` or `*mut`");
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
                return self.error("an array length must be a literal or a constant name");
            };
            self.at += 1;
            self.expect_punct(']')?;
            return Ok(Ty::Array(Box::new(inner), len.replace('_', "")));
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
                _ => self.error("`Option` is supported only around a C function pointer"),
            };
        }
        if self.is_punct(0, '<') {
            return self.error(format!("generic type {name} has no C spelling"));
        }
        Ok(primitive(&name).map_or(Ty::Named(name), Ty::Prim))
    }

    fn fn_pointer(&mut self) -> Result<Ty, SourceError> {
        self.eat_ident("unsafe");
        if self.eat_ident("extern") {
            match self.peek(0) {
                Some(Tok::Str(abi)) if abi == "C" => self.at += 1,
                _ => return self.error("a function pointer must be `extern \"C\"`"),
            }
        } else {
            return self.error("a function pointer must be `extern \"C\"`");
        }
        if !self.eat_ident("fn") {
            return self.error("expected `fn`");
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
