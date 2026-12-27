// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The census's TOML 1.1 reader for the ledgers, the layer table, the
//! toolchain file, Cargo manifests, Cargo configuration and lock files.
//!
//! The reader checks the whole TOML 1.1 grammar and its table rules: a key or
//! table is defined once, a table defined by a header is not extended by
//! dotted keys and the reverse, and an inline table is closed. The census
//! admits strings, integers, Booleans, arrays and tables. A float or a date or
//! time is refused, except in a Cargo manifest or configuration, where it is
//! kept as its source text because no check reads it. A value nested deeper
//! than [`MAX_DEPTH`] levels is refused, so no walk of a document recurses
//! without bound.

use std::{collections::BTreeMap, fmt};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Value {
    Str(String),
    Bool(bool),
    Int(i64),
    Array(Vec<Self>),
    Table(BTreeMap<String, Self>),
}

impl Value {
    pub(crate) fn to_json(&self) -> purrdf_lex::json::Value {
        use purrdf_lex::json::Value as Json;
        match self {
            Self::Str(text) => Json::from(text),
            Self::Bool(flag) => Json::from(*flag),
            Self::Int(number) => Json::from(*number),
            Self::Array(items) => items.iter().map(Self::to_json).collect(),
            Self::Table(entries) => Json::object(
                entries
                    .iter()
                    .map(|(key, value)| (key.as_str(), value.to_json())),
            ),
        }
    }
}

/// The deepest a value may sit below the document root: the tables, the arrays
/// of tables and their elements, and the arrays and inline tables above it,
/// each counted as one level. Every walk of a parsed document, its conversions and its drop
/// included, recurses at most this deep.
pub(crate) const MAX_DEPTH: usize = 128;

/// Why a document was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// The text breaks the TOML 1.1 grammar or its table rules, or holds a
    /// value the census does not admit.
    Grammar,
    /// A value sits deeper than [`MAX_DEPTH`].
    TooDeep,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Error {
    pub(crate) kind: Kind,
    pub(crate) line: usize,
    pub(crate) message: String,
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}
impl std::error::Error for Error {}
impl thin_rust_error::StructuredError for Error {
    thin_rust_error::error_visit! {
        @record self { kind, line, message } => "census-toml" {
            "kind" => Code(match self.kind {
                Kind::Grammar => "grammar",
                Kind::TooDeep => "too-deep",
            }),
            "line" => Unsigned(self.line as u128),
            "message" => Text(&self.message),
        }
    }
}

/// Parse a ledger, layer table, toolchain file or lock file.
pub(crate) fn parse(text: &str) -> Result<BTreeMap<String, Value>, Error> {
    parse_with(text, false)
}

/// Parse a Cargo manifest or configuration: a float or date/time value is kept
/// as its source text, because no check reads it and a valid file may carry one.
pub(crate) fn parse_manifest(text: &str) -> Result<BTreeMap<String, Value>, Error> {
    parse_with(text, true)
}

fn parse_with(text: &str, lenient: bool) -> Result<BTreeMap<String, Value>, Error> {
    let mut reader = Reader {
        text,
        bytes: text.as_bytes(),
        at: 0,
        lenient,
        depth: 0,
    };
    let root = reader.document()?;
    Ok(root.into_entries())
}

/// How a table came to exist, which decides how it may be extended.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Origin {
    /// Named on the path of a header; a later header may define it.
    Implicit,
    /// Defined by its own header or as an element of an array of tables.
    Header,
    /// Created by a dotted key; dotted keys of the same table extend it.
    Dotted,
    /// An inline table or a table inside a static array: closed.
    Inline,
}

enum Node {
    Value(Value),
    Table(Table),
    Tables(Vec<Table>),
}

struct Table {
    origin: Origin,
    entries: BTreeMap<String, Node>,
}

impl Table {
    const fn new(origin: Origin) -> Self {
        Self {
            origin,
            entries: BTreeMap::new(),
        }
    }

    fn into_entries(self) -> BTreeMap<String, Value> {
        self.entries
            .into_iter()
            .map(|(key, node)| (key, node.into_value()))
            .collect()
    }
}

impl Node {
    fn into_value(self) -> Value {
        match self {
            Self::Value(value) => value,
            Self::Table(table) => Value::Table(table.into_entries()),
            Self::Tables(tables) => Value::Array(
                tables
                    .into_iter()
                    .map(|table| Value::Table(table.into_entries()))
                    .collect(),
            ),
        }
    }
}

struct Reader<'a> {
    text: &'a str,
    bytes: &'a [u8],
    at: usize,
    lenient: bool,
    /// How deep the value being read sits below the root.
    depth: usize,
}

type Result<T, E = Error> = std::result::Result<T, E>;

impl Reader<'_> {
    fn error_at(&self, at: usize, message: impl Into<String>) -> Error {
        let end = at.min(self.bytes.len());
        Error {
            kind: Kind::Grammar,
            line: self.bytes[..end]
                .iter()
                .fold(1, |line, &byte| line + usize::from(byte == b'\n')),
            message: message.into(),
        }
    }

    fn error(&self, message: impl Into<String>) -> Error {
        self.error_at(self.at, message)
    }

    /// Enter a value `levels` deeper than the current one, refusing a depth
    /// past [`MAX_DEPTH`] at `at`. Returns the depth to restore afterwards.
    fn descend(&mut self, at: usize, levels: usize) -> Result<usize> {
        let outer = self.depth;
        let inner = outer.saturating_add(levels);
        if inner > MAX_DEPTH {
            return Err(Error {
                kind: Kind::TooDeep,
                ..self.error_at(
                    at,
                    format!("a value is nested deeper than {MAX_DEPTH} levels"),
                )
            });
        }
        self.depth = inner;
        Ok(outer)
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.at).copied()
    }

    fn peek_at(&self, offset: usize) -> Option<u8> {
        self.bytes.get(self.at + offset).copied()
    }

    fn starts_with(&self, prefix: &str) -> bool {
        self.bytes[self.at..].starts_with(prefix.as_bytes())
    }

    fn eat(&mut self, byte: u8) -> bool {
        let found = self.peek() == Some(byte);
        if found {
            self.at += 1;
        }
        found
    }

    fn expect(&mut self, byte: u8, what: &str) -> Result<()> {
        if self.eat(byte) {
            Ok(())
        } else {
            Err(self.error(format!("expected {what}")))
        }
    }

    fn whitespace(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t')) {
            self.at += 1;
        }
    }

    /// A comment, if one starts here. Control characters other than tab are
    /// refused inside it.
    fn comment(&mut self) -> Result<()> {
        if !self.eat(b'#') {
            return Ok(());
        }
        while let Some(byte) = self.peek() {
            match byte {
                b'\n' => break,
                b'\r' if self.peek_at(1) == Some(b'\n') => break,
                b'\t' => {}
                0..=0x1f | 0x7f => return Err(self.error("control character in a comment")),
                _ => {}
            }
            self.at += 1;
        }
        Ok(())
    }

    /// Whitespace, an optional comment and the end of the line or document.
    fn line_end(&mut self) -> Result<()> {
        self.whitespace();
        self.comment()?;
        if self.peek().is_none() || self.newline() {
            Ok(())
        } else {
            Err(self.error("expected the end of the line"))
        }
    }

    /// Consume one LF or CRLF line ending, if one starts here.
    fn newline(&mut self) -> bool {
        if self.eat(b'\n') {
            return true;
        }
        let crlf = self.starts_with("\r\n");
        if crlf {
            self.at += 2;
        }
        crlf
    }

    /// Whitespace, comments and newlines inside an array or inline table.
    fn array_space(&mut self) -> Result<()> {
        loop {
            self.whitespace();
            self.comment()?;
            if !self.newline() {
                return Ok(());
            }
        }
    }

    fn document(&mut self) -> Result<Table> {
        let mut root = Table::new(Origin::Header);
        let mut current: Vec<String> = Vec::new();
        loop {
            self.whitespace();
            match self.peek() {
                None => return Ok(root),
                Some(b'#' | b'\n') => self.line_end()?,
                Some(b'\r') => self.line_end()?,
                Some(b'[') => {
                    let start = self.at;
                    let array = self.peek_at(1) == Some(b'[');
                    self.at += if array { 2 } else { 1 };
                    self.whitespace();
                    let path = self.key()?;
                    self.whitespace();
                    self.expect(b']', "`]` closing the table header")?;
                    if array {
                        self.expect(b']', "`]]` closing the array of tables header")?;
                    }
                    self.line_end()?;
                    self.depth = 0;
                    self.descend(start, header_depth(&root, &path, array))?;
                    header(&mut root, &path, array)
                        .map_err(|message| self.error_at(start, message))?;
                    current = path;
                }
                Some(_) => {
                    let start = self.at;
                    let (path, value) = self.key_value()?;
                    self.line_end()?;
                    let table = resolve(&mut root, &current)
                        .map_err(|message| self.error_at(start, message))?;
                    insert(table, &path, value).map_err(|message| self.error_at(start, message))?;
                }
            }
        }
    }

    fn key(&mut self) -> Result<Vec<String>> {
        let mut path = vec![self.simple_key()?];
        loop {
            let mark = self.at;
            self.whitespace();
            if !self.eat(b'.') {
                self.at = mark;
                return Ok(path);
            }
            self.whitespace();
            path.push(self.simple_key()?);
        }
    }

    fn simple_key(&mut self) -> Result<String> {
        match self.peek() {
            Some(b'"') => {
                if self.starts_with("\"\"\"") {
                    return Err(self.error("a multi-line string cannot be a key"));
                }
                self.basic_string()
            }
            Some(b'\'') => {
                if self.starts_with("'''") {
                    return Err(self.error("a multi-line string cannot be a key"));
                }
                self.literal_string()
            }
            _ => {
                let start = self.at;
                while matches!(
                    self.peek(),
                    Some(b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-')
                ) {
                    self.at += 1;
                }
                if self.at == start {
                    return Err(self.error("expected a key"));
                }
                Ok(self.text[start..self.at].to_owned())
            }
        }
    }

    fn key_value(&mut self) -> Result<(Vec<String>, Node)> {
        let start = self.at;
        let path = self.key()?;
        self.whitespace();
        self.expect(b'=', "`=` after the key")?;
        self.whitespace();
        let outer = self.descend(start, path.len())?;
        let value = self.value()?;
        self.depth = outer;
        Ok((path, value))
    }

    fn value(&mut self) -> Result<Node> {
        match self.peek() {
            Some(b'"') => {
                let text = if self.starts_with("\"\"\"") {
                    self.multiline_basic_string()?
                } else {
                    self.basic_string()?
                };
                Ok(Node::Value(Value::Str(text)))
            }
            Some(b'\'') => {
                let text = if self.starts_with("'''") {
                    self.multiline_literal_string()?
                } else {
                    self.literal_string()?
                };
                Ok(Node::Value(Value::Str(text)))
            }
            Some(b'[') => self.array(),
            Some(b'{') => self.inline_table(),
            Some(_) => self.bare_value(),
            None => Err(self.error("expected a value")),
        }
    }

    fn array(&mut self) -> Result<Node> {
        let outer = self.descend(self.at, 1)?;
        self.at += 1;
        let mut items = Vec::new();
        loop {
            self.array_space()?;
            if self.eat(b']') {
                break;
            }
            items.push(self.value()?.into_value());
            self.array_space()?;
            if self.eat(b']') {
                break;
            }
            self.expect(b',', "`,` or `]` in the array")?;
        }
        self.depth = outer;
        Ok(Node::Value(Value::Array(items)))
    }

    /// An inline table. As TOML 1.1 admits, its members may span lines and
    /// carry comments, and the last may be followed by a comma.
    fn inline_table(&mut self) -> Result<Node> {
        self.at += 1;
        let mut table = Table::new(Origin::Dotted);
        loop {
            self.array_space()?;
            if self.eat(b'}') {
                break;
            }
            let start = self.at;
            let (path, value) = self.key_value()?;
            insert(&mut table, &path, value).map_err(|message| self.error_at(start, message))?;
            self.array_space()?;
            if self.eat(b'}') {
                break;
            }
            self.expect(b',', "`,` or `}` in the inline table")?;
        }
        table.origin = Origin::Inline;
        Ok(Node::Table(table))
    }

    /// An integer, float, Boolean or date/time: a run of the characters such a
    /// value may contain, classified afterwards.
    fn bare_value(&mut self) -> Result<Node> {
        let start = self.at;
        while let Some(byte) = self.peek() {
            let date_space = byte == b' '
                && self.at > start
                && self.bytes[start..self.at].len() == 10
                && self.bytes[start + 4] == b'-'
                && self.peek_at(1).is_some_and(|next| next.is_ascii_digit());
            if byte.is_ascii_alphanumeric()
                || matches!(byte, b'+' | b'-' | b'_' | b'.' | b':')
                || date_space
            {
                self.at += 1;
            } else {
                break;
            }
        }
        let token = &self.text[start..self.at];
        let refuse = |reader: &Self, message: &str| Err(reader.error_at(start, message));
        match token {
            "true" => return Ok(Node::Value(Value::Bool(true))),
            "false" => return Ok(Node::Value(Value::Bool(false))),
            "" => return refuse(self, "expected a value"),
            _ => {}
        }
        match integer(token) {
            Integer::Fits(number) => return Ok(Node::Value(Value::Int(number))),
            Integer::TooWide => return refuse(self, "the integer does not fit 64 bits"),
            Integer::Other => {}
        }
        if !(is_float(token) || is_date_time(token)) {
            return refuse(self, "expected a value");
        }
        if self.lenient {
            Ok(Node::Value(Value::Str(token.to_owned())))
        } else {
            refuse(
                self,
                "the census ledger schema does not admit floating-point or date/time fields",
            )
        }
    }

    fn basic_string(&mut self) -> Result<String> {
        self.at += 1;
        let mut text = String::new();
        loop {
            match self.peek() {
                None | Some(b'\n') => return Err(self.error("unterminated string")),
                Some(b'"') => {
                    self.at += 1;
                    return Ok(text);
                }
                Some(b'\\') => self.escape(&mut text)?,
                Some(_) => self.literal_char(&mut text, false)?,
            }
        }
    }

    fn multiline_basic_string(&mut self) -> Result<String> {
        self.at += 3;
        self.skip_first_newline();
        let mut text = String::new();
        loop {
            if self.starts_with("\"\"\"") {
                // Up to two quotes may close the content before the delimiter.
                let mut quotes = 3;
                while self.peek_at(quotes) == Some(b'"') && quotes < 5 {
                    quotes += 1;
                }
                text.extend(std::iter::repeat_n('"', quotes - 3));
                self.at += quotes;
                return Ok(text);
            }
            match self.peek() {
                None => return Err(self.error("unterminated multi-line string")),
                Some(b'\\') => {
                    let mark = self.at;
                    self.at += 1;
                    self.whitespace();
                    if self.newline() {
                        // A line-ending backslash trims the following whitespace.
                        loop {
                            self.whitespace();
                            if !self.newline() {
                                break;
                            }
                        }
                    } else {
                        self.at = mark;
                        self.escape(&mut text)?;
                    }
                }
                Some(_) => self.literal_char(&mut text, true)?,
            }
        }
    }

    fn literal_string(&mut self) -> Result<String> {
        self.at += 1;
        let mut text = String::new();
        loop {
            match self.peek() {
                None | Some(b'\n') => return Err(self.error("unterminated string")),
                Some(b'\'') => {
                    self.at += 1;
                    return Ok(text);
                }
                Some(_) => self.literal_char(&mut text, false)?,
            }
        }
    }

    fn multiline_literal_string(&mut self) -> Result<String> {
        self.at += 3;
        self.skip_first_newline();
        let mut text = String::new();
        loop {
            if self.starts_with("'''") {
                let mut quotes = 3;
                while self.peek_at(quotes) == Some(b'\'') && quotes < 5 {
                    quotes += 1;
                }
                text.extend(std::iter::repeat_n('\'', quotes - 3));
                self.at += quotes;
                return Ok(text);
            }
            if self.peek().is_none() {
                return Err(self.error("unterminated multi-line string"));
            }
            self.literal_char(&mut text, true)?;
        }
    }

    fn skip_first_newline(&mut self) {
        if self.peek() == Some(b'\n') {
            self.at += 1;
        } else if self.starts_with("\r\n") {
            self.at += 2;
        }
    }

    /// One unescaped character: tab and, in a multi-line string, a newline
    /// are the only control characters admitted.
    fn literal_char(&mut self, text: &mut String, multiline: bool) -> Result<()> {
        let Some(character) = self.text[self.at..].chars().next() else {
            return Err(self.error("unterminated string"));
        };
        let admitted = match character {
            '\t' => true,
            '\n' => multiline,
            '\r' => multiline && self.peek_at(1) == Some(b'\n'),
            '\u{0}'..='\u{1f}' | '\u{7f}' => false,
            _ => true,
        };
        if !admitted {
            return Err(self.error("control character in a string"));
        }
        text.push(character);
        self.at += character.len_utf8();
        Ok(())
    }

    fn escape(&mut self, text: &mut String) -> Result<()> {
        let start = self.at;
        self.at += 1;
        let Some(byte) = self.peek() else {
            return Err(self.error("unterminated escape"));
        };
        self.at += 1;
        let character = match byte {
            b'b' => '\u{8}',
            b't' => '\t',
            b'n' => '\n',
            b'f' => '\u{c}',
            b'r' => '\r',
            b'e' => '\u{1b}',
            b'"' => '"',
            b'\\' => '\\',
            b'x' => {
                let digits = self
                    .bytes
                    .get(self.at..self.at + 2)
                    .and_then(|pair| {
                        let high = purrdf_hash::hex::nibble(pair[0])?;
                        let low = purrdf_hash::hex::nibble(pair[1])?;
                        Some((u32::from(high) << 4) | u32::from(low))
                    })
                    .ok_or_else(|| self.error_at(start, "invalid Unicode escape"))?;
                self.at += 2;
                char::from_u32(digits)
                    .ok_or_else(|| self.error_at(start, "escape names no Unicode scalar value"))?
            }
            b'u' | b'U' => {
                let (decoded, consumed) = purrdf_lex::terminals::decode_uchar(&self.bytes[start..])
                    .map_err(|cause| match cause {
                        purrdf_lex::terminals::UcharError::NotAScalar => {
                            self.error_at(start, "escape names no Unicode scalar value")
                        }
                        _ => self.error_at(start, "invalid Unicode escape"),
                    })?;
                self.at = start + consumed;
                decoded
            }
            _ => return Err(self.error_at(start, "invalid escape")),
        };
        text.push(character);
        Ok(())
    }
}

/// How deep below the root the table a header names sits: one level for each
/// path segment, and one more for each segment that is an array of tables,
/// whose last element the path enters, or that the header appends to.
fn header_depth(root: &Table, path: &[String], array: bool) -> usize {
    let mut depth = path.len() + usize::from(array);
    let mut table = Some(root);
    for key in path.iter().take(path.len().saturating_sub(1)) {
        table = match table.and_then(|table| table.entries.get(key)) {
            Some(Node::Table(next)) => Some(next),
            Some(Node::Tables(tables)) => {
                depth += 1;
                tables.last()
            }
            _ => None,
        };
    }
    depth
}

/// Define the table or array element a header names.
fn header(root: &mut Table, path: &[String], array: bool) -> Result<(), String> {
    let (last, parents) = path.split_last().ok_or("an empty table header")?;
    let mut table = root;
    for key in parents {
        let node = table
            .entries
            .entry(key.clone())
            .or_insert_with(|| Node::Table(Table::new(Origin::Implicit)));
        table = match node {
            Node::Table(next) if next.origin != Origin::Inline => next,
            Node::Tables(tables) => tables
                .last_mut()
                .ok_or("an array of tables without an element")?,
            _ => return Err(format!("`{key}` is not a table that a header may extend")),
        };
    }
    match (table.entries.get_mut(last), array) {
        (None, false) => {
            table
                .entries
                .insert(last.clone(), Node::Table(Table::new(Origin::Header)));
        }
        (None, true) => {
            table
                .entries
                .insert(last.clone(), Node::Tables(vec![Table::new(Origin::Header)]));
        }
        (Some(Node::Table(existing)), false) if existing.origin == Origin::Implicit => {
            existing.origin = Origin::Header;
        }
        (Some(Node::Tables(tables)), true) => tables.push(Table::new(Origin::Header)),
        _ => return Err(format!("`{last}` is defined more than once")),
    }
    Ok(())
}

/// The table that key/value lines after the latest header belong to.
fn resolve<'t>(root: &'t mut Table, path: &[String]) -> Result<&'t mut Table, String> {
    let mut table = root;
    for key in path {
        table = match table.entries.get_mut(key) {
            Some(Node::Table(next)) => next,
            Some(Node::Tables(tables)) => tables
                .last_mut()
                .ok_or("an array of tables without an element")?,
            _ => return Err(format!("the table `{key}` is not defined")),
        };
    }
    Ok(table)
}

/// Insert a dotted key into `table`, creating the dotted tables on its way.
fn insert(table: &mut Table, path: &[String], value: Node) -> Result<(), String> {
    let (last, parents) = path.split_last().ok_or("an empty key")?;
    let mut table = table;
    for key in parents {
        let node = table
            .entries
            .entry(key.clone())
            .or_insert_with(|| Node::Table(Table::new(Origin::Dotted)));
        table = match node {
            Node::Table(next) if next.origin == Origin::Dotted => next,
            _ => {
                return Err(format!(
                    "`{key}` is not a table that a dotted key may extend"
                ));
            }
        };
    }
    if table.entries.contains_key(last) {
        return Err(format!("`{last}` is defined more than once"));
    }
    table.entries.insert(last.clone(), value);
    Ok(())
}

/// What a bare token is when read as a TOML integer.
enum Integer {
    /// An integer within `i64`.
    Fits(i64),
    /// An integer outside `i64`.
    TooWide,
    /// Not an integer token.
    Other,
}

fn integer(token: &str) -> Integer {
    let (radix, digits, negative) = if let Some(rest) = token.strip_prefix("0x") {
        (16, rest, false)
    } else if let Some(rest) = token.strip_prefix("0o") {
        (8, rest, false)
    } else if let Some(rest) = token.strip_prefix("0b") {
        (2, rest, false)
    } else if let Some(rest) = token.strip_prefix('-') {
        (10, rest, true)
    } else {
        (10, token.strip_prefix('+').unwrap_or(token), false)
    };
    if !underscored(digits, |byte| char::from(byte).is_digit(radix)) {
        return Integer::Other;
    }
    if radix == 10 && digits.len() > 1 && digits.starts_with('0') {
        return Integer::Other;
    }
    let plain: String = digits
        .chars()
        .filter(|&character| character != '_')
        .collect();
    i128::from_str_radix(&plain, radix)
        .ok()
        .and_then(|magnitude| i64::try_from(if negative { -magnitude } else { magnitude }).ok())
        .map_or(Integer::TooWide, Integer::Fits)
}

/// Digits accepted by `digit`, with each underscore between two digits.
fn underscored(text: &str, digit: impl Fn(u8) -> bool) -> bool {
    let bytes = text.as_bytes();
    !bytes.is_empty()
        && bytes.iter().enumerate().all(|(index, &byte)| {
            digit(byte)
                || (byte == b'_'
                    && index > 0
                    && index + 1 < bytes.len()
                    && digit(bytes[index - 1])
                    && digit(bytes[index + 1]))
        })
}

fn is_float(token: &str) -> bool {
    let unsigned = token
        .strip_prefix('+')
        .or_else(|| token.strip_prefix('-'))
        .unwrap_or(token);
    if matches!(unsigned, "inf" | "nan") {
        return true;
    }
    let decimal = |text: &str| underscored(text, |byte| byte.is_ascii_digit());
    let (mantissa, exponent) = match unsigned.find(['e', 'E']) {
        Some(at) => (&unsigned[..at], Some(&unsigned[at + 1..])),
        None => (unsigned, None),
    };
    let (whole, fraction) = match mantissa.split_once('.') {
        Some((whole, fraction)) => (whole, Some(fraction)),
        None => (mantissa, None),
    };
    let whole_ok = decimal(whole) && !(whole.len() > 1 && whole.starts_with('0'));
    let fraction_ok = fraction.is_none_or(decimal);
    let exponent_ok = exponent.is_none_or(|exponent| {
        decimal(
            exponent
                .strip_prefix('+')
                .or_else(|| exponent.strip_prefix('-'))
                .unwrap_or(exponent),
        )
    });
    whole_ok && fraction_ok && exponent_ok && (fraction.is_some() || exponent.is_some())
}

/// RFC 3339 dates, times and date-times as TOML 1.1 admits them, with
/// calendar and clock ranges checked: seconds may be omitted, a second may be
/// a leap second, and February has 29 days in a Gregorian leap year.
fn is_date_time(token: &str) -> bool {
    let number = |text: &str, count: usize| {
        (text.len() == count && text.bytes().all(|byte| byte.is_ascii_digit()))
            .then(|| text.parse::<u32>().ok())
            .flatten()
    };
    let date = |text: &str| {
        let parts: Vec<&str> = text.split('-').collect();
        let [year, month, day] = parts.as_slice() else {
            return false;
        };
        let (Some(year), Some(month), Some(day)) =
            (number(year, 4), number(month, 2), number(day, 2))
        else {
            return false;
        };
        let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
        let last = match month {
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            4 | 6 | 9 | 11 => 30,
            2 if leap => 29,
            2 => 28,
            _ => return false,
        };
        (1..=last).contains(&day)
    };
    let time = |text: &str| {
        let (clock, fraction) = match text.split_once('.') {
            Some((clock, fraction)) => (clock, Some(fraction)),
            None => (text, None),
        };
        let parts: Vec<&str> = clock.split(':').collect();
        let fields_ok = match parts.as_slice() {
            [hour, minute] => {
                fraction.is_none()
                    && number(hour, 2).is_some_and(|hour| hour < 24)
                    && number(minute, 2).is_some_and(|minute| minute < 60)
            }
            [hour, minute, second] => {
                number(hour, 2).is_some_and(|hour| hour < 24)
                    && number(minute, 2).is_some_and(|minute| minute < 60)
                    && number(second, 2).is_some_and(|second| second <= 60)
            }
            _ => false,
        };
        fields_ok
            && fraction.is_none_or(|fraction| {
                !fraction.is_empty() && fraction.bytes().all(|byte| byte.is_ascii_digit())
            })
    };
    let offset_time = |text: &str| {
        if let Some(local) = text.strip_suffix(['Z', 'z']) {
            return time(local);
        }
        match text.rfind(['+', '-']) {
            Some(at) => {
                let offset: Vec<&str> = text[at + 1..].split(':').collect();
                time(&text[..at])
                    && matches!(offset.as_slice(), [hour, minute]
                        if number(hour, 2).is_some_and(|hour| hour < 24)
                            && number(minute, 2).is_some_and(|minute| minute < 60))
            }
            None => time(text),
        }
    };
    if date(token) || time(token) {
        return true;
    }
    match token.find(['T', 't', ' ']) {
        Some(10) => date(&token[..10]) && offset_time(&token[11..]),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::{Kind, MAX_DEPTH, Value, parse, parse_manifest};

    #[test]
    fn arrays_of_tables_nest_under_their_last_element() {
        let root = parse(
            "# comment\n[[job]]\nid = \"a\"\n[[job.variant]]\nsymbol = 'x'\n[job.forbidden]\nnames = [\n  '^a$', # why\n  \"b\\u0041\",\n]\n[[job]]\nid = \"b\"\nenforced = true\ncount = -3\n",
        )
        .expect("the subset parses");
        let Some(Value::Array(jobs)) = root.get("job") else {
            panic!("job is an array");
        };
        assert_eq!(jobs.len(), 2);
        let Value::Table(first) = &jobs[0] else {
            panic!("a job is a table");
        };
        let Some(Value::Table(forbidden)) = first.get("forbidden") else {
            panic!("forbidden is a table");
        };
        assert_eq!(
            forbidden.get("names"),
            Some(&Value::Array(vec![
                Value::Str("^a$".to_owned()),
                Value::Str("bA".to_owned())
            ]))
        );
        let Value::Table(second) = &jobs[1] else {
            panic!("a job is a table");
        };
        assert_eq!(second.get("enforced"), Some(&Value::Bool(true)));
        assert_eq!(second.get("count"), Some(&Value::Int(-3)));
    }

    /// Each malformed document, redefinition and unadmitted value is refused
    /// on the line that holds it.
    #[test]
    fn malformed_grammar_and_unsupported_ledger_values_keep_their_line() {
        for (source, line) in [
            ("a = 1.5\n", 1),
            ("a = 1\na = 2\n", 2),
            ("[t]\n[t]\n", 2),
            ("a = \"open\n", 1),
            ("a = 1 b\n", 1),
            ("a.b = 1\n[a.b]\n", 2),
            ("[a.b]\n[a]\nb.c = 1\n", 3),
            ("a = { b = 1 }\na.c = 2\n", 2),
            ("a = [1]\n[[a]]\n", 2),
            ("a = 012\n", 1),
            ("a = 9223372036854775808\n", 1),
            ("a = 1979-05-27\n", 1),
            ("a = \"\\q\"\n", 1),
            ("a = { b = 1,, }\n", 1),
            ("\n\na = 'x\u{1}'\n", 3),
        ] {
            let error = parse(source).expect_err(source);
            assert_eq!(error.line, line, "{source:?}: {error}");
        }
    }

    /// The neighbouring valid spellings of every refusal above are read.
    #[test]
    fn the_neighbouring_valid_spellings_are_accepted() {
        for source in [
            "a = { b = 1 }\n",
            "\n\na = \"\"\"x\"\"\"\n",
            "a.b = 1\n",
            "a = 0x10\n",
            "a = []\n",
            "a = \"x\" # trailing comment\n",
            "a = 1_000\n",
            "a = +7\n",
            "[t]\nb = 1\n",
            "a = 'C:\\path'\n",
            "[a.b]\n[a]\nc = 1\n",
            "a.b = 1\n[a.c]\n",
            "a = -9223372036854775808\n",
            "a = 0\n",
            "[[a]]\n[[a]]\n[a.b]\n",
            "a = [\n  1,\n  # note\n  2,\n]\r\nb = 'x'\r\n",
            "a = \"\\e\\x41\"\n",
            "a = { b = 1,\n  # note\n  c = 2, }\n",
        ] {
            parse(source).unwrap_or_else(|error| panic!("{source:?}: {error}"));
        }
    }

    /// A value at `MAX_DEPTH` is read, and one level deeper is refused as too
    /// deep on its line, whether the depth comes from nested arrays, dotted key
    /// segments, a header or nested arrays of tables, where an array and its
    /// element are a level each; a document nested far past the limit is
    /// refused rather than exhausting the stack.
    #[test]
    fn nesting_is_bounded_and_the_bound_itself_is_read() {
        let arrays =
            |depth: usize| format!("x = 1\na = {}{}\n", "[".repeat(depth), "]".repeat(depth));
        let dotted = |depth: usize| format!("{} = 1\n", vec!["k"; depth].join("."));
        let header = |depth: usize| format!("[{}]\nv = 1\n", vec!["h"; depth - 1].join("."));
        // The element named by the last of `MAX_DEPTH / 2` nested headers sits
        // at `MAX_DEPTH`; a value inside it is one level deeper.
        let mut tables = String::new();
        for segments in 1..=MAX_DEPTH / 2 {
            std::fmt::Write::write_fmt(
                &mut tables,
                format_args!("[[{}]]\n", vec!["t"; segments].join(".")),
            )
            .expect("a String takes every write");
        }
        for (label, accepted, refused) in [
            ("arrays", arrays(MAX_DEPTH - 1), arrays(MAX_DEPTH)),
            ("dotted keys", dotted(MAX_DEPTH), dotted(MAX_DEPTH + 1)),
            ("header", header(MAX_DEPTH), header(MAX_DEPTH + 1)),
            (
                "arrays of tables",
                tables.clone(),
                format!("{tables}v = 1\n"),
            ),
            ("far past", arrays(MAX_DEPTH - 1), arrays(100_000)),
        ] {
            parse(&accepted).unwrap_or_else(|error| panic!("{label}: {error}"));
            let error = parse(&refused).expect_err(label);
            assert_eq!(
                (error.kind, error.line),
                (Kind::TooDeep, refused.lines().count()),
                "{label}: {error}"
            );
        }
    }

    /// A manifest keeps a float or date/time as its source text, and decodes
    /// every string form to the same text.
    #[test]
    fn manifest_values_keep_their_source_text() {
        let root = parse_manifest(concat!(
            "ratio = 1_0.5e-3\nwhen = 1979-05-27T07:32:00.25-07:00\nday = 1979-05-27\n",
            "basic = \"tab\\there \\u00e9\"\nliteral = '\\n stays'\n",
            "multi = \"\"\"\nfirst \\\n   second\"\"\"\"\nraw = '''\nline\n'''\n",
        ))
        .expect("a valid manifest");
        let text = |key: &str| match root.get(key) {
            Some(Value::Str(text)) => text.as_str(),
            other => panic!("{key}: {other:?}"),
        };
        assert_eq!(text("ratio"), "1_0.5e-3");
        assert_eq!(text("when"), "1979-05-27T07:32:00.25-07:00");
        assert_eq!(text("day"), "1979-05-27");
        assert_eq!(text("basic"), "tab\there é");
        assert_eq!(text("literal"), "\\n stays");
        assert_eq!(text("multi"), "first second\"");
        assert_eq!(text("raw"), "line\n");
        assert!(parse_manifest("a = 2023-02-29\n").is_err());
        assert!(parse_manifest("a = 2024-02-29 07:32Z\n").is_ok());
        assert!(parse_manifest("a = 07:32:61\n").is_err());
        assert!(parse_manifest("a = 07:32:60\n").is_ok());
    }
}
