// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
//! Resolved expressions for search planning, language translation and generation.
//! A literal contains complete UTF-8 scalars. A class consumes one scalar.
//! Only the parser constructs nested expressions.

pub use crate::class::Class;

/// Zero-width condition on a UTF-8 boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Look {
    /// Start of input.
    Start,
    /// End of input.
    End,
    /// Start of a line delimited by LF.
    StartLF,
    /// End of a line delimited by LF.
    EndLF,
    /// Start of a line delimited by CR, LF or CRLF.
    StartCRLF,
    /// End of a line delimited by CR, LF or CRLF.
    EndCRLF,
    /// A word boundary.
    Word,
    /// Both neighbours have the same word status.
    NonWord,
    /// First boundary of a word.
    WordStart,
    /// Last boundary of a word.
    WordEnd,
    /// No word scalar immediately before the boundary.
    LeftClear,
    /// No word scalar immediately after the boundary.
    RightClear,
    /// A word boundary using ASCII word characters.
    AsciiWord,
    /// Equal word status on both sides under ASCII classification.
    AsciiNonWord,
    /// Start of an ASCII word.
    AsciiStart,
    /// End of an ASCII word.
    AsciiEnd,
    /// No ASCII word character on the left.
    AsciiLeftClear,
    /// No ASCII word character on the right.
    AsciiRightClear,
}

/// One group with an index in opening-parenthesis order.
#[derive(Debug)]
pub struct Capture {
    /// Group number, starting at one.
    pub index: usize,
    /// Explicit group name, if present.
    pub name: Option<Box<str>>,
    /// Captured expression.
    pub sub: Box<Hir>,
}

/// A quantified expression with inclusive count bounds.
#[derive(Debug)]
pub struct Repetition {
    /// Least allowed number of iterations.
    pub min: u32,
    /// Greatest allowed number of iterations, or unbounded.
    pub max: Option<u32>,
    /// Prefer continuing the repetition over leaving it.
    pub greedy: bool,
    /// Repeated expression.
    pub sub: Box<Hir>,
}

/// An expression after flags, escapes and character set operations are resolved.
#[derive(Debug)]
pub enum HirKind {
    /// Match the empty string.
    Empty,
    /// Exact, nonempty text.
    Literal(String),
    /// One scalar in a set.
    Class(Class),
    /// Zero-width assertion.
    Look(Look),
    /// Record a span.
    Capture(Capture),
    /// Repeat a child expression.
    Repetition(Repetition),
    /// Match every child in order.
    Concat(Vec<Hir>),
    /// Try branches in source order.
    Alternation(Vec<Hir>),
}

/// Parsed pattern with conservative bounds on consumed bytes and assertions.
#[derive(Debug)]
pub struct Hir {
    pub(crate) kind: HirKind,
    min: usize,
    max: Option<usize>,
    looks: u32,
}

impl Hir {
    /// Construct an expression matching the supplied text verbatim.
    pub fn literal(text: String) -> Self {
        if text.is_empty() {
            return Self::new(HirKind::Empty);
        }
        let len = text.len();
        Self {
            kind: HirKind::Literal(text),
            min: len,
            max: Some(len),
            looks: 0,
        }
    }

    pub(crate) fn append(&mut self, c: char) {
        let HirKind::Literal(text) = &mut self.kind else {
            unreachable!("the parser appends to a literal")
        };
        text.push(c);
        self.min = text.len();
        self.max = Some(self.min);
    }

    pub(crate) fn new(kind: HirKind) -> Self {
        let (min, max, looks) = match &kind {
            HirKind::Empty => (0, Some(0), 0),
            HirKind::Literal(s) => (s.len(), Some(s.len()), 0),
            HirKind::Class(c) => (1, Some(c.max_width()), 0),
            HirKind::Look(look) => (0, Some(0), 1 << (*look as u32)),
            HirKind::Capture(c) => (c.sub.min, c.sub.max, c.sub.looks),
            HirKind::Repetition(r) => (
                r.sub.min.saturating_mul(r.min as usize),
                r.sub
                    .max
                    .zip(r.max)
                    .and_then(|(n, m)| n.checked_mul(m as usize)),
                r.sub.looks,
            ),
            HirKind::Concat(items) => {
                items
                    .iter()
                    .fold((0usize, Some(0usize), 0), |(min, max, looks), h| {
                        (
                            min.saturating_add(h.min),
                            max.zip(h.max).and_then(|(a, b)| a.checked_add(b)),
                            looks | h.looks,
                        )
                    })
            }
            HirKind::Alternation(items) => {
                items
                    .iter()
                    .fold((usize::MAX, Some(0usize), 0), |(min, max, looks), h| {
                        (
                            min.min(h.min),
                            max.zip(h.max).map(|(a, b)| a.max(b)),
                            looks | h.looks,
                        )
                    })
            }
        };
        Self {
            kind,
            min,
            max,
            looks,
        }
    }

    /// Inspect the root of this expression.
    pub const fn kind(&self) -> &HirKind {
        &self.kind
    }
    /// Take the resolved expression and its owned strings and child nodes.
    pub fn into_kind(self) -> HirKind {
        self.kind
    }

    /// Lower bound on the number of bytes consumed.
    pub const fn minimum_len(&self) -> usize {
        self.min
    }
    /// Upper bound on the number of bytes consumed when finite and representable.
    pub const fn maximum_len(&self) -> Option<usize> {
        self.max
    }
    /// Whether this expression has any zero-width conditions.
    pub const fn has_assertions(&self) -> bool {
        self.looks != 0
    }
    /// Whether testing needs context beyond the current position.
    pub const fn needs_right_context(&self) -> bool {
        self.looks & !((1 << Look::Start as u32) | (1 << Look::StartLF as u32)) != 0
    }
}
