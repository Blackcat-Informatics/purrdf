// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
//! Parse UTF-8 directly into resolved nodes. Group and set frames live
//! on explicit stacks. Literal runs are joined only after quantification.
use crate::{
    Error,
    hir::{Capture, Class, Hir, HirKind, Look, Repetition},
    unicode::{ALPHABETIC, NUMBERS, SPACE, contains},
};
use std::collections::BTreeMap;

const DEPTH: usize = 250;
// Count source bytes, syntax nodes and intermediate interval lists separately
// from the expanded program. A short source can name a large set repeatedly.
const PARSE_BUDGET: usize = 32 << 20;

const fn meta(c: char) -> bool {
    matches!(
        c,
        '\\' | '.'
            | '+'
            | '*'
            | '?'
            | '('
            | ')'
            | '|'
            | '['
            | ']'
            | '{'
            | '}'
            | '^'
            | '$'
            | '#'
            | '&'
            | '-'
            | '~'
    )
}

/// Quote metacharacters for use as literal text outside verbose mode.
pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    escape_into(s, &mut out);
    out
}

/// Append quoted text to the output without clearing it.
pub fn escape_into(s: &str, out: &mut String) {
    for c in s.chars() {
        if meta(c) {
            out.push('\\');
        }
        out.push(c);
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct Flags(u8);

impl Flags {
    const fn key(c: char) -> u8 {
        match c {
            'i' => 1,
            'm' => 2,
            's' => 4,
            'R' => 8,
            'x' => 16,
            'U' => 32,
            'u' => 64,
            _ => 0,
        }
    }
    fn change(&mut self, c: char, on: bool) {
        let bit = Self::key(c);
        if on {
            self.0 |= bit;
        } else {
            self.0 &= !bit;
        }
    }
    const fn has(self, c: char) -> bool {
        self.0 & Self::key(c) != 0
    }
}

/// Initial parsing modes for Unicode string expressions.
#[derive(Debug, Clone, Copy)]
pub struct Parser(Flags);

impl Default for Parser {
    fn default() -> Self {
        Self(Flags(Flags::key('u')))
    }
}
impl Parser {
    /// Set Unicode simple case folding for literals and classes.
    pub fn case_insensitive(&mut self, yes: bool) -> &mut Self {
        self.0.change('i', yes);
        self
    }
    /// Set whether a dot includes the line terminator.
    pub fn dot_matches_new_line(&mut self, yes: bool) -> &mut Self {
        self.0.change('s', yes);
        self
    }
    /// Set line-relative anchors.
    pub fn multi_line(&mut self, yes: bool) -> &mut Self {
        self.0.change('m', yes);
        self
    }

    /// Resolve syntax, ranges, assertions and capture numbers.
    ///
    /// # Errors
    /// Returns an error at the offending byte for malformed expressions,
    /// unsupported escapes or nesting beyond 250 levels. Returns
    /// [`Error::CompiledTooBig`] when the source, nodes and interval lists
    /// exceed the 32 MiB parsing budget.
    pub fn parse(&self, source: &str) -> Result<Hir, Error> {
        self.reader(source)?.expression()
    }

    // A zero count erases a subtree, but the group still has a position
    // and a name in the replacement language.
    pub(crate) fn parse_pattern(self, source: &str) -> Result<(Hir, usize, crate::Names), Error> {
        let mut reader = self.reader(source)?;
        let hir = reader.expression()?;
        let groups = reader.groups + 1;
        let names = if reader.names.is_empty() {
            None
        } else {
            let mut names = vec![None; groups];
            for (name, index) in reader.names {
                names[index] = Some(name.into());
            }
            Some(names.into())
        };
        Ok((hir, groups, names))
    }

    fn reader(self, source: &str) -> Result<Reader<'_>, Error> {
        Ok(Reader {
            source,
            at: 0,
            flags: self.0,
            remaining: PARSE_BUDGET
                .checked_sub(source.len())
                .ok_or(Error::CompiledTooBig(PARSE_BUDGET))?,
            names: BTreeMap::new(),
            groups: 0,
        })
    }
}

#[derive(Default)]
struct Group {
    parts: Vec<Hir>,
    alternatives: Vec<Hir>,
    capture: Option<(usize, Option<Box<str>>)>,
    saved: Flags,
    offset: usize,
}
impl Group {
    fn sequence(&mut self) -> Hir {
        match self.parts.len() {
            0 => Hir::new(HirKind::Empty),
            1 => self.parts.pop().expect("one concatenation member"),
            _ => Hir::new(HirKind::Concat(std::mem::take(&mut self.parts))),
        }
    }
    // Each branch consumes exactly one scalar and writes no captures.
    // For any particular input all viable branches therefore agree on the
    // span and registers. A single class also exposes the byte prefilter.
    fn scalar_alternatives(branches: &[Hir]) -> Option<Class> {
        let mut set = Class::default();
        for branch in branches {
            let HirKind::Literal(text) = branch.kind() else {
                return None;
            };
            let c = text.chars().next()?;
            if c.len_utf8() != text.len() {
                return None;
            }
            set.add(c, c);
        }
        set.normalize();
        Some(set)
    }

    fn finish(mut self) -> Hir {
        let mut node = self.sequence();
        if !self.alternatives.is_empty() {
            self.alternatives.push(node);
            node = if let Some(set) = Self::scalar_alternatives(&self.alternatives) {
                Hir::new(HirKind::Class(set))
            } else {
                Hir::new(HirKind::Alternation(self.alternatives))
            };
        }
        if let Some((index, name)) = self.capture {
            node = Hir::new(HirKind::Capture(Capture {
                index,
                name,
                sub: Box::new(node),
            }));
        }
        node
    }
}

#[derive(Default)]
struct Bracket {
    offset: usize,
    inverted: bool,
    before: Option<(Class, char)>,
    union: Class,
    members: usize,
}
impl Bracket {
    fn finish(mut self, flags: Flags) -> Class {
        self.union.normalize();
        if flags.has('i') {
            self.union.fold(!flags.has('u'));
        }
        let set = match self.before {
            None => self.union,
            Some((left, op)) => left.combine(op, &self.union),
        };
        if self.inverted { set.complement() } else { set }
    }
}

enum Atom {
    Scalar(char),
    Set(Class),
    Assertion(Look),
    Node(Hir),
}

struct Reader<'a> {
    source: &'a str,
    at: usize,
    flags: Flags,
    remaining: usize,
    names: BTreeMap<&'a str, usize>,
    groups: usize,
}

const fn syntax(offset: usize, reason: &'static str) -> Error {
    Error::Syntax { offset, reason }
}

impl<'a> Reader<'a> {
    fn charge(&mut self, bytes: usize) -> Result<(), Error> {
        self.remaining = self
            .remaining
            .checked_sub(bytes)
            .ok_or(Error::CompiledTooBig(PARSE_BUDGET))?;
        Ok(())
    }

    fn rest(&self) -> &'a str {
        &self.source[self.at..]
    }
    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }
    fn next(&mut self) -> Option<char> {
        let mut chars = self.rest().char_indices();
        let (_, c) = chars.next()?;
        self.at += chars.offset();
        Some(c)
    }
    fn eat(&mut self, s: &str) -> bool {
        if self.rest().starts_with(s) {
            self.at += s.len();
            true
        } else {
            false
        }
    }
    fn delimited(&mut self, end: char) -> Result<&'a str, Error> {
        let (body, _) = self
            .rest()
            .split_once(end)
            .ok_or_else(|| syntax(self.at, "missing closing delimiter"))?;
        self.at += body.len() + end.len_utf8();
        Ok(body)
    }
    fn space(&mut self) {
        if self.flags.has('x') {
            loop {
                while let Some(c) = self.peek().filter(|&c| contains(SPACE, c as u32)) {
                    self.at += c.len_utf8();
                }
                if !self.eat("#") {
                    break;
                }
                self.at += self.rest().find('\n').unwrap_or_else(|| self.rest().len());
            }
        }
    }

    fn expression(&mut self) -> Result<Hir, Error> {
        let mut frames = Vec::<Group>::new();
        let mut group = Group::default();
        loop {
            self.space();
            let offset = self.at;
            let Some(c) = self.next() else { break };
            let atom = match c {
                '(' => {
                    if frames.len() >= DEPTH {
                        return Err(syntax(offset, "group nesting exceeds 250"));
                    }
                    if let Some(child) = self.open(offset)? {
                        frames.push(std::mem::replace(&mut group, child));
                    }
                    continue;
                }
                ')' => {
                    let parent = frames
                        .pop()
                        .ok_or_else(|| syntax(offset, "unexpected closing parenthesis"))?;
                    self.flags = group.saved;
                    Atom::Node(std::mem::replace(&mut group, parent).finish())
                }
                '|' => {
                    self.charge(size_of::<Hir>())?;
                    let branch = group.sequence();
                    group.alternatives.push(branch);
                    continue;
                }
                '*' | '+' | '?' | '{' => return Err(syntax(offset, "repetition has no operand")),
                '[' => Atom::Set(self.class(offset)?),
                '\\' => self.escape(offset)?,
                '^' | '$' => Atom::Assertion(match (c, self.flags.has('m'), self.flags.has('R')) {
                    ('^', false, _) => Look::Start,
                    ('$', false, _) => Look::End,
                    ('^', true, false) => Look::StartLF,
                    ('$', true, false) => Look::EndLF,
                    ('^', true, true) => Look::StartCRLF,
                    _ => Look::EndCRLF,
                }),
                '.' => {
                    if !self.flags.has('u') {
                        return Err(syntax(offset, "byte dot can split UTF-8"));
                    }
                    Atom::Set(if self.flags.has('s') {
                        Class::default().complement()
                    } else if self.flags.has('R') {
                        Class::fixed(&[(10, 10), (13, 13)]).complement()
                    } else {
                        Class::fixed(&[(10, 10)]).complement()
                    })
                }
                c => Atom::Scalar(c),
            };
            self.space();
            let quantified = matches!(self.peek(), Some('*' | '+' | '?' | '{'));
            let mut node = match atom {
                Atom::Scalar(c) if !self.flags.has('i') => {
                    if !quantified
                        && let Some(last) = group.parts.last_mut()
                        && matches!(last.kind(), HirKind::Literal(_))
                    {
                        last.append(c);
                        continue;
                    }
                    Hir::literal(c.to_string())
                }
                Atom::Scalar(c) => {
                    let mut class = Class::range(c, c);
                    class.fold(!self.flags.has('u'));
                    Self::set_node(class)
                }
                Atom::Set(set) => {
                    self.charge(size_of_val(set.ranges()))?;
                    Self::set_node(set)
                }
                Atom::Assertion(look) => Hir::new(HirKind::Look(look)),
                Atom::Node(hir) => hir,
            };
            if quantified {
                self.charge(size_of::<Hir>())?;
                node = self.repeat(node)?;
                self.space();
                if matches!(self.peek(), Some('*' | '+' | '?' | '{')) {
                    return Err(syntax(self.at, "nested quantifier requires a group"));
                }
            }
            if !matches!(node.kind(), HirKind::Empty) {
                self.charge(size_of::<Hir>())?;
                group.parts.push(node);
            }
        }
        if !frames.is_empty() {
            return Err(syntax(group.offset, "unclosed group"));
        }
        Ok(group.finish())
    }

    fn set_node(set: Class) -> Hir {
        if let Some(c) = set.singleton() {
            Hir::literal(c.to_string())
        } else {
            Hir::new(HirKind::Class(set))
        }
    }

    fn open(&mut self, offset: usize) -> Result<Option<Group>, Error> {
        let saved = self.flags;
        let mut capture = true;
        let mut name = None;
        if self.eat("?") {
            if self.eat("P<") || self.eat("<") {
                let label = self.delimited('>')?;
                if label.is_empty()
                    || !label.chars().enumerate().all(|(i, c)| {
                        c == '_'
                            || contains(ALPHABETIC, c as u32)
                            || (i > 0
                                && (contains(NUMBERS, c as u32) || matches!(c, '.' | '[' | ']')))
                    })
                {
                    return Err(syntax(offset, "invalid capture name"));
                }
                if self.names.insert(label, self.groups + 1).is_some() {
                    return Err(syntax(offset, "duplicate capture name"));
                }
                name = Some(label.into());
            } else {
                capture = false;
                let mut on = true;
                let mut seen = 0;
                let mut after_dash = false;
                loop {
                    let Some(flag) = self.next() else {
                        return Err(syntax(offset, "unclosed mode group"));
                    };
                    if matches!(flag, ':' | ')') {
                        if after_dash || (flag == ')' && seen == 0) {
                            return Err(syntax(offset, "empty mode specification"));
                        }
                        if flag == ')' {
                            return Ok(None);
                        }
                        break;
                    }
                    if flag == '-' && on {
                        on = false;
                        after_dash = true;
                        continue;
                    }
                    let key = Flags::key(flag);
                    if key == 0 || seen & key != 0 {
                        return Err(syntax(
                            self.at - flag.len_utf8(),
                            "unknown or duplicate mode",
                        ));
                    }
                    seen |= key;
                    self.flags.change(flag, on);
                    after_dash = false;
                }
            }
        }
        let capture = capture.then(|| {
            self.groups += 1;
            (self.groups, name)
        });
        Ok(Some(Group {
            capture,
            saved,
            offset,
            ..Group::default()
        }))
    }

    fn number(&mut self) -> Result<u32, Error> {
        let start = self.at;
        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.at += 1;
        }
        self.source[start..self.at]
            .parse()
            .map_err(|_| syntax(start, "expected a 32-bit repetition count"))
    }
    fn repeat(&mut self, node: Hir) -> Result<Hir, Error> {
        let offset = self.at;
        let (mut min, mut max) = match self.next() {
            Some('+') => (1, None),
            Some('*') => (0, None),
            Some('?') => (0, Some(1)),
            Some('{') => {
                self.space();
                let min = self.number()?;
                self.space();
                let max = if self.eat(",") {
                    self.space();
                    if self.peek() == Some('}') {
                        None
                    } else {
                        Some(self.number()?)
                    }
                } else {
                    Some(min)
                };
                self.space();
                if !self.eat("}") || max.is_some_and(|n| n < min) {
                    return Err(syntax(offset, "invalid repetition range"));
                }
                (min, max)
            }
            _ => unreachable!("quantifier is present"),
        };
        self.space();
        let greedy = self.eat("?") == self.flags.has('U');
        if node.maximum_len() == Some(0) {
            min = min.min(1);
            max = Some(max.unwrap_or(1).min(1));
        }
        if max == Some(0) {
            return Ok(Hir::new(HirKind::Empty));
        }
        if min == 1 && max == Some(1) {
            return Ok(node);
        }
        Ok(Hir::new(HirKind::Repetition(Repetition {
            min,
            max,
            greedy,
            sub: Box::new(node),
        })))
    }

    fn escape(&mut self, offset: usize) -> Result<Atom, Error> {
        let c = self
            .next()
            .ok_or_else(|| syntax(offset, "trailing backslash"))?;
        let ascii = !self.flags.has('u');
        if let Some(set) = Class::shorthand(c, ascii) {
            if ascii && c.is_ascii_uppercase() {
                return Err(syntax(offset, "negative byte escape can split UTF-8"));
            }
            return Ok(Atom::Set(set));
        }
        let scalar = match c {
            'A' => return Ok(Atom::Assertion(Look::Start)),
            'z' => return Ok(Atom::Assertion(Look::End)),
            'b' | 'B' | '<' | '>' => {
                let boundary = match c {
                    'B' => "none",
                    '<' => "start",
                    '>' => "end",
                    _ if self.rest().starts_with("{start") || self.rest().starts_with("{end") => {
                        self.at += 1;
                        self.delimited('}')?
                    }
                    _ => "both",
                };
                return Ok(Atom::Assertion(match (ascii, boundary) {
                    (true, "start") => Look::AsciiStart,
                    (true, "end") => Look::AsciiEnd,
                    (true, "start-half") => Look::AsciiLeftClear,
                    (true, "end-half") => Look::AsciiRightClear,
                    (true, "none") => Look::AsciiNonWord,
                    (true, "both") => Look::AsciiWord,
                    (false, "start") => Look::WordStart,
                    (false, "end") => Look::WordEnd,
                    (false, "start-half") => Look::LeftClear,
                    (false, "end-half") => Look::RightClear,
                    (false, "none") => Look::NonWord,
                    (false, "both") => Look::Word,
                    _ => return Err(syntax(offset, "invalid word boundary")),
                }));
            }
            'p' | 'P' => {
                if ascii {
                    return Err(syntax(offset, "Unicode property requires Unicode mode"));
                }
                let tag = if self.eat("{") {
                    self.delimited('}')?
                } else {
                    let start = self.at;
                    self.next()
                        .ok_or_else(|| syntax(start, "missing Unicode category"))?;
                    &self.source[start..self.at]
                };
                let mut set = Class::property(tag)
                    .ok_or_else(|| syntax(offset, "unknown Unicode property"))?;
                if self.flags.has('i') {
                    set.fold(false);
                }
                return Ok(Atom::Set(if c == 'P' { set.complement() } else { set }));
            }
            'x' | 'u' | 'U' => {
                let digits = if self.eat("{") {
                    self.delimited('}')?
                } else {
                    let width = match c {
                        'x' => 2,
                        'u' => 4,
                        _ => 8,
                    };
                    let digits = self
                        .rest()
                        .get(..width)
                        .ok_or_else(|| syntax(offset, "incomplete hexadecimal escape"))?;
                    self.at += width;
                    digits
                };
                let Some(ch) =
                    purrdf_hash::hex::parse_u32(digits.as_bytes()).and_then(char::from_u32)
                else {
                    return Err(syntax(offset, "invalid scalar escape"));
                };
                if ascii && c == 'x' && !ch.is_ascii() {
                    return Err(syntax(offset, "invalid UTF-8 escape"));
                }
                ch
            }
            'a' => '\x07',
            'f' => '\x0c',
            't' => '\t',
            'v' => '\x0b',
            'n' => '\n',
            'r' => '\r',
            c if c.is_ascii_punctuation() || contains(SPACE, c as u32) => c,
            _ => return Err(syntax(offset, "unrecognized escape")),
        };
        Ok(Atom::Scalar(scalar))
    }

    fn member(&mut self) -> Result<Atom, Error> {
        let offset = self.at;
        match self.next() {
            Some('\\') => self.escape(offset),
            Some(c) => Ok(Atom::Scalar(c)),
            None => Err(syntax(offset, "missing class member")),
        }
    }

    fn bracket(&mut self, offset: usize) -> Bracket {
        self.space();
        Bracket {
            offset,
            inverted: self.eat("^"),
            ..Bracket::default()
        }
    }

    fn class(&mut self, offset: usize) -> Result<Class, Error> {
        let mut frames = Vec::<Bracket>::new();
        let mut current = self.bracket(offset);
        loop {
            self.space();
            if self.rest().is_empty() {
                return Err(syntax(current.offset, "unclosed character class"));
            }
            if current.members > 0 && self.eat("]") {
                let set = current.finish(self.flags);
                self.charge(size_of_val(set.ranges()))?;
                if let Some(mut outer) = frames.pop() {
                    outer.union.union(set);
                    outer.members += 1;
                    current = outer;
                    continue;
                }
                if !self.flags.has('u') && set.ranges().last().is_some_and(|&(_, hi)| hi > 127) {
                    return Err(syntax(offset, "byte class can split UTF-8"));
                }
                return Ok(set);
            }
            if current.members > 0
                && let Some(op) = self.peek()
                && matches!(op, '-' | '&' | '~')
                && self.rest().as_bytes().get(1) == Some(&(op as u8))
            {
                self.at += 2;
                let inverted = std::mem::take(&mut current.inverted);
                let offset = current.offset;
                let left = current.finish(self.flags);
                self.charge(size_of_val(left.ranges()))?;
                current = Bracket {
                    inverted,
                    offset,
                    before: Some((left, op)),
                    ..Bracket::default()
                };
                continue;
            }
            if self.eat("[") {
                if self.eat(":") {
                    let invert = self.eat("^");
                    let name = self.delimited(':')?;
                    if !self.eat("]") {
                        return Err(syntax(self.at, "unclosed ASCII class"));
                    }
                    let mut set =
                        Class::posix(name).ok_or_else(|| syntax(self.at, "unknown ASCII class"))?;
                    if self.flags.has('i') {
                        set.fold(!self.flags.has('u'));
                    }
                    current
                        .union
                        .union(if invert { set.complement() } else { set });
                    current.members += 1;
                    continue;
                }
                if frames.len() >= DEPTH {
                    return Err(syntax(self.at - 1, "character class nesting exceeds 250"));
                }
                frames.push(current);
                current = self.bracket(self.at - 1);
                continue;
            }
            let start = self.at;
            match self.member()? {
                Atom::Scalar(lo) => {
                    self.space();
                    let dash = self.at;
                    let range = (lo != '-' || current.members > 0)
                        && !self.rest().starts_with("--")
                        && self.eat("-");
                    self.space();
                    let hi = if range && !matches!(self.peek(), Some(']' | '[')) {
                        let Atom::Scalar(hi) = self.member()? else {
                            return Err(syntax(start, "class range needs a scalar endpoint"));
                        };
                        if lo > hi {
                            return Err(syntax(start, "reversed character range"));
                        }
                        hi
                    } else {
                        self.at = dash;
                        lo
                    };
                    self.charge(size_of::<(u32, u32)>())?;
                    current.union.add(lo, hi);
                }
                Atom::Set(set) => {
                    self.charge(size_of_val(set.ranges()))?;
                    current.union.union(set);
                }
                _ => return Err(syntax(start, "assertion in character class")),
            }
            current.members += 1;
        }
    }
}
