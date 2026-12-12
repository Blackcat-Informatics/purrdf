// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Strings matching a regular expression.
//!
//! Generation walks the same resolved syntax tree as the matcher.
//! Each generated string matches the entire pattern.
//!
//! * a literal is emitted as is;
//! * a character class draws a character uniformly from the class, shrinking
//!   to the class's lowest character;
//! * an alternation draws a branch uniformly, shrinking to the first;
//! * a repetition draws a count uniformly between its bounds, shrinking to
//!   the minimum; an unbounded repetition (`*`, `+`, `{n,}`) is capped at 32
//!   repetitions beyond its minimum, or at 32 in all when the minimum is 0 or
//!   1;
//! * the anchors `^`, `$`, `\A` and `\z` generate nothing — every string is
//!   already a full match;
//! * a word boundary (`\b`, `\B` and their variants) cannot be generated
//!   character by character and is refused when the pattern is parsed, as is
//!   a byte-oriented class or literal that is not valid UTF-8.

use std::fmt;
use std::sync::Arc;

use purrdf_regex::hir::{Class, Hir, HirKind, Look};

use super::choices::{Choices, Invalid};
use super::collection::{SizeRange, Sizer};
use super::strategy::Strategy;

/// The extra repetitions an unbounded repetition may generate.
const UNBOUNDED_EXTRA: u32 = 32;

/// A pattern `purrdf-regex` refused, or one this generator cannot honour.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegexError {
    pattern: String,
    message: String,
}

impl fmt::Display for RegexError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "cannot generate strings for /{}/: {}",
            self.pattern, self.message
        )
    }
}

impl std::error::Error for RegexError {}

#[derive(Debug)]
enum Node {
    Empty,
    Literal(String),
    /// Inclusive scalar-value ranges, sorted and disjoint, and their total
    /// number of characters.
    Class(Class, u64),
    Repeat(Box<Self>, SizeRange),
    Concat(Vec<Self>),
    Alternation(Vec<Self>),
}

/// Strings matching one pattern; see the module documentation.
#[derive(Clone)]
pub struct RegexStrategy {
    pattern: Arc<str>,
    root: Arc<Node>,
}

impl fmt::Debug for RegexStrategy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("RegexStrategy").field(&self.pattern).finish()
    }
}

impl RegexStrategy {
    /// The pattern the strategy generates matches of.
    pub fn pattern(&self) -> &str {
        &self.pattern
    }
}

/// Strings fully matching `pattern`, or the reason it cannot be generated.
pub fn string_regex(pattern: &str) -> Result<RegexStrategy, RegexError> {
    let error = |message: String| RegexError {
        pattern: pattern.to_owned(),
        message,
    };
    let hir = purrdf_regex::Parser::default()
        .parse(pattern)
        .map_err(|parse| error(parse.to_string()))?;
    let root = compile(hir).map_err(error)?;
    Ok(RegexStrategy {
        pattern: pattern.into(),
        root: Arc::new(root),
    })
}

/// Strings fully matching `pattern`. A pattern that cannot be generated is a
/// defect in the test that names it, so it panics with the reason.
pub fn regex(pattern: &str) -> RegexStrategy {
    string_regex(pattern).unwrap_or_else(|error| panic!("{error}"))
}

fn compile(hir: Hir) -> Result<Node, String> {
    Ok(match hir.into_kind() {
        HirKind::Empty => Node::Empty,
        HirKind::Literal(text) => Node::Literal(text),
        HirKind::Class(class) => class_node(class)?,
        HirKind::Look(look) => match look {
            Look::Start
            | Look::End
            | Look::StartLF
            | Look::EndLF
            | Look::StartCRLF
            | Look::EndCRLF => Node::Empty,
            other => return Err(format!("the assertion {other:?} cannot be generated")),
        },
        HirKind::Repetition(repetition) => {
            let max = repetition.max.unwrap_or_else(|| {
                if repetition.min <= 1 {
                    UNBOUNDED_EXTRA
                } else {
                    repetition.min.saturating_add(UNBOUNDED_EXTRA)
                }
            });
            Node::Repeat(
                Box::new(compile(*repetition.sub)?),
                SizeRange::new(repetition.min as usize, max as usize),
            )
        }
        HirKind::Capture(capture) => compile(*capture.sub)?,
        HirKind::Concat(parts) => {
            Node::Concat(parts.into_iter().map(compile).collect::<Result<_, _>>()?)
        }
        HirKind::Alternation(branches) => Node::Alternation(
            branches
                .into_iter()
                .map(compile)
                .collect::<Result<_, _>>()?,
        ),
    })
}

fn class_node(class: Class) -> Result<Node, String> {
    let total: u64 = class
        .ranges()
        .iter()
        .map(|&(start, end)| u64::from(end - start + 1))
        .sum();
    if total == 0 {
        return Err("a character class matches nothing".into());
    }
    Ok(Node::Class(class, total))
}

fn generate(node: &Node, choices: &mut Choices, out: &mut String) -> Result<(), Invalid> {
    match node {
        Node::Empty => {}
        Node::Literal(text) => out.push_str(text),
        Node::Class(class, total) => {
            let mut index = choices.draw(total - 1)?;
            for &(start, end) in class.ranges() {
                let size = u64::from(end - start + 1);
                if index < size {
                    let code = start + index as u32;
                    out.push(char::from_u32(code).expect("class intervals contain only scalars"));
                    return Ok(());
                }
                index -= size;
            }
            unreachable!("the index is below the class's total");
        }
        Node::Repeat(sub, size) => {
            let sizer = Sizer::start(choices, *size);
            let mut count = 0;
            while sizer.more(choices, count, false)? {
                generate(sub, choices, out)?;
                count += 1;
            }
        }
        Node::Concat(parts) => {
            for part in parts {
                generate(part, choices, out)?;
            }
        }
        Node::Alternation(branches) => {
            let index = choices.draw((branches.len() - 1) as u64)? as usize;
            generate(&branches[index], choices, out)?;
        }
    }
    Ok(())
}

impl Strategy for RegexStrategy {
    type Value = String;

    fn generate(&self, choices: &mut Choices) -> Result<String, Invalid> {
        let mut out = String::new();
        generate(&self.root, choices, &mut out)?;
        Ok(out)
    }
}
