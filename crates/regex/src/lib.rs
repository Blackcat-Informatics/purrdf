// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
//! Unicode string regular expressions with leftmost-first spans and captures.
//! Patterns use Rust-style regular expression syntax. The input and all returned
//! offsets are UTF-8. A compiled pattern can be shared across threads.
//!
//! Optimization guide: <https://blackcat-informatics.github.io/purrdf/guides/crates/regex.html>

#![forbid(unsafe_code)]
#![doc = include_str!("../README.md")]

mod blocks;
mod class;
mod compile;
pub mod hir;
mod parser;
mod pike;
mod plan;
pub mod unicode;

use std::{
    borrow::Cow,
    fmt,
    ops::{Index, Range},
    sync::Arc,
};

pub use parser::{Parser, escape, escape_into};
use pike::Scratch;
use plan::Plan;
pub use plan::{Run, Runs};

type Names = Option<Arc<[Option<Box<str>>]>>;

/// A compilation failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// Invalid regular expression, with the offending source location.
    Syntax {
        /// Byte at which parsing failed.
        offset: usize,
        /// Grammar condition that failed.
        reason: &'static str,
    },
    /// The program exceeds this byte budget.
    CompiledTooBig(usize),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Syntax { offset, reason } => {
                write!(f, "regular expression at byte {offset}: {reason}")
            }
            Self::CompiledTooBig(bytes) => {
                write!(f, "compiled regular expression exceeds {bytes} bytes")
            }
        }
    }
}

impl Error {
    /// First byte of the offending syntax, when reported by the parser.
    #[must_use]
    pub fn offset(&self) -> Option<usize> {
        match self {
            Self::Syntax { offset, .. } => Some(*offset),
            Self::CompiledTooBig(_) => None,
        }
    }
}

impl std::error::Error for Error {}

/// Shared budget for regular and dialect-specific matchers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MatchLimits {
    /// Remaining work across all searches.
    pub steps: u64,
    /// Maximum number of simultaneous states.
    pub states: usize,
}

impl Default for MatchLimits {
    fn default() -> Self {
        Self {
            steps: 10_000_000,
            states: 65_536,
        }
    }
}

/// A work request that exceeds the caller's remaining budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MatchLimit {
    /// Steps left before the request.
    pub steps: u64,
    /// Steps requested.
    pub requested: u64,
    /// States that would be live.
    pub active_states: usize,
    /// Maximum number of simultaneous states.
    pub maximum_states: usize,
}

impl fmt::Display for MatchLimit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "pattern needs {} steps and {} states, with {} steps and {} states available",
            self.requested, self.active_states, self.steps, self.maximum_states
        )
    }
}

impl std::error::Error for MatchLimit {}

impl MatchLimits {
    /// Admit one unit of work and deduct its steps.
    ///
    /// # Errors
    /// Return the unmodified budget and request if either limit is exceeded.
    pub fn admit(&mut self, steps: u64, states: usize) -> Result<(), MatchLimit> {
        if steps > self.steps || states > self.states {
            return Err(MatchLimit {
                steps: self.steps,
                requested: steps,
                active_states: states,
                maximum_states: self.states,
            });
        }
        self.steps -= steps;
        Ok(())
    }

    // Only inspect the admitted prefix, including for a short witness of
    // a counted expression. A truncated miss cannot establish absence.
    fn literal(
        &mut self,
        input: &str,
        needle: &str,
        program: Option<&compile::Program>,
    ) -> Result<bool, MatchLimit> {
        let end = input
            .len()
            .min(usize::try_from(self.steps).unwrap_or(usize::MAX));
        let prefix = &input[..input.floor_char_boundary(end)];
        if needle.len() <= prefix.len()
            && let Some(start) = program.map_or(Some(0), |p| p.candidate(prefix, 0))
            && let Some(at) = prefix[start..].find(needle)
        {
            self.admit((start + at + needle.len()) as u64, 1)?;
            return Ok(true);
        }
        // The searched prefix is spent even if the next scalar cannot fit.
        // Keep any partial scalar's allowance available to the caller.
        self.admit(prefix.len() as u64, 1)?;
        if prefix.len() < input.len() {
            self.admit((input.len() - prefix.len()) as u64, 1)?;
        }
        Ok(false)
    }
}

/// Compilation settings for one pattern.
#[derive(Debug)]
pub struct RegexBuilder<'a> {
    source: &'a str,
    parser: Parser,
    limit: usize,
}

impl<'a> RegexBuilder<'a> {
    /// Start with Unicode matching and a ten MiB program budget.
    #[must_use]
    pub fn new(source: &'a str) -> Self {
        Self {
            source,
            parser: Parser::default(),
            limit: 10 << 20,
        }
    }

    /// Set the initial Unicode simple case folding mode.
    pub fn case_insensitive(&mut self, yes: bool) -> &mut Self {
        self.parser.case_insensitive(yes);
        self
    }

    /// Set whether a dot also matches a line feed.
    pub fn dot_matches_new_line(&mut self, yes: bool) -> &mut Self {
        self.parser.dot_matches_new_line(yes);
        self
    }

    /// Set whether anchors match line boundaries.
    pub fn multi_line(&mut self, yes: bool) -> &mut Self {
        self.parser.multi_line(yes);
        self
    }

    /// Limit the combined size of instructions and character classes in bytes.
    pub const fn size_limit(&mut self, bytes: usize) -> &mut Self {
        self.limit = bytes;
        self
    }

    /// Compile the pattern.
    ///
    /// # Errors
    /// Returns the syntax error or exceeded program budget.
    pub fn build(&self) -> Result<Regex, Error> {
        self.build_with(|_| ()).map(|(regex, ())| regex)
    }

    /// Compile and derive additional search metadata from the same parsed
    /// expression, including the active modes and resolved character sets.
    ///
    /// # Errors
    /// Returns the syntax error or exceeded program budget.
    pub fn build_with<T>(&self, inspect: impl FnOnce(&hir::Hir) -> T) -> Result<(Regex, T), Error> {
        let (hir, groups, names) = self.parser.parse_pattern(self.source)?;
        let plan = Plan::build(&hir, groups, self.limit)?;
        let data = inspect(&hir);
        Ok((
            Regex(Arc::new(Compiled {
                source: self.source.into(),
                plan,
                groups,
                names,
            })),
            data,
        ))
    }
}

#[derive(Debug)]
struct Compiled {
    source: Box<str>,
    plan: Plan,
    groups: usize,
    names: Names,
}

/// An immutable regular expression over UTF-8 strings.
#[derive(Debug, Clone)]
pub struct Regex(Arc<Compiled>);

impl Regex {
    /// Compile a pattern with the default settings.
    ///
    /// # Errors
    /// Returns the syntax error or exceeded program budget.
    pub fn new(source: &str) -> Result<Self, Error> {
        RegexBuilder::new(source).build()
    }

    /// The original pattern, without any builder settings.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0.source
    }

    /// Number of capture slots including group zero, the entire match.
    #[must_use]
    pub fn captures_len(&self) -> usize {
        self.0.groups
    }

    fn names(&self) -> Option<&Arc<[Option<Box<str>>]>> {
        self.0.names.as_ref()
    }

    /// Group names in capture index order. The whole match and unnamed
    /// groups have no name.
    pub fn capture_names(&self) -> impl ExactSizeIterator<Item = Option<&str>> {
        let names = self.names();
        (0..self.captures_len()).map(move |index| names?.get(index)?.as_deref())
    }

    /// Whether any substring matches.
    #[must_use]
    pub fn is_match(&self, input: &str) -> bool {
        self.is_match_at(input, 0)
    }

    /// Search from the given byte offset, preserving context for assertions.
    /// Returns false beyond the input or inside a scalar.
    #[must_use]
    pub fn is_match_at(&self, input: &str, from: usize) -> bool {
        input.is_char_boundary(from) && self.0.plan.test(input, from)
    }

    /// Search within a shared work budget. An entry costs one step.
    /// Unanchored literals charge through the first witness or the end
    /// of input. Anchored literals charge the affix. Class runs charge
    /// each predicate and bitsets charge at least one step per scalar
    /// and one per candidate transition. Each compact plan occupies one state.
    /// General programs charge initialization of the visited table and each
    /// instruction, admitting live paths before a split.
    ///
    /// # Errors
    /// Returns the first work request that exceeds either limit. Previously
    /// admitted work stays charged.
    pub fn try_is_match(&self, input: &str, limits: &mut MatchLimits) -> Result<bool, MatchLimit> {
        limits.admit(1, 1)?;
        match &self.0.plan {
            Plan::Literal {
                text,
                start: false,
                end: false,
            } => limits.literal(input, text, None),
            Plan::Literal { text, .. } => {
                limits.admit(text.len().min(input.len()) as u64, 1)?;
                Ok(self.is_match(input))
            }
            Plan::Runs { runs, classes, .. } => runs.try_match(input, |id, c| {
                limits.admit(1, 1)?;
                Ok(classes[id].contains(c))
            }),
            Plan::Machine { program, bits } => {
                if let Some(needle) = &program.witness {
                    return limits.literal(input, needle, Some(program));
                }
                if let Some(bits) = bits {
                    return bits.test(program, input, |steps| limits.admit(steps, 1));
                }
                Scratch::default()
                    .run::<true, _>(program, input, 0, 0, &mut [], &mut |steps, states| {
                        limits.admit(steps, states)
                    })
                    .map(|m| m.is_some())
            }
        }
    }

    /// The first match in leftmost-first order.
    #[must_use]
    pub fn find<'h>(&self, input: &'h str) -> Option<Match<'h>> {
        self.find_at(input, 0)
    }

    /// First match starting at or after a byte offset, retaining the input
    /// before it for assertions. Invalid UTF-8 boundaries yield no match.
    #[must_use]
    pub fn find_at<'h>(&self, input: &'h str, from: usize) -> Option<Match<'h>> {
        if !input.is_char_boundary(from) {
            return None;
        }
        let (start, end) = self
            .0
            .plan
            .search(input, from, &mut Scratch::default(), &mut [])?;
        Some(Match { input, start, end })
    }

    /// Participating groups of the first match.
    #[must_use]
    pub fn captures<'h>(&self, input: &'h str) -> Option<Captures<'h>> {
        self.captures_at(input, 0)
    }

    /// Captures of the first match starting at or after a byte offset.
    /// Invalid UTF-8 boundaries yield no match.
    #[must_use]
    pub fn captures_at<'h>(&self, input: &'h str, from: usize) -> Option<Captures<'h>> {
        let mut locations = CaptureLocations::default();
        let whole = self.captures_read_at(&mut locations, input, from)?;
        Some(Captures {
            whole,
            slots: locations.slots,
            names: self.names().cloned(),
        })
    }

    /// Create reusable capture and search storage for this pattern.
    #[must_use]
    pub fn capture_locations(&self) -> CaptureLocations {
        CaptureLocations {
            slots: Vec::with_capacity(self.slot_count()),
            ..CaptureLocations::default()
        }
    }

    fn slot_count(&self) -> usize {
        let groups = self.captures_len();
        if groups > 1 { groups * 2 } else { 0 }
    }

    /// Write the first match's offsets into caller-owned storage. A miss
    /// clears participation for every group.
    pub fn captures_read<'h>(
        &self,
        locations: &mut CaptureLocations,
        input: &'h str,
    ) -> Option<Match<'h>> {
        self.captures_read_at(locations, input, 0)
    }

    /// Search from a byte offset, retaining the full assertion context.
    /// A miss or invalid UTF-8 boundary clears all group participation.
    pub fn captures_read_at<'h>(
        &self,
        locations: &mut CaptureLocations,
        input: &'h str,
        from: usize,
    ) -> Option<Match<'h>> {
        locations.whole = None;
        if !input.is_char_boundary(from) {
            return None;
        }
        locations.slots.resize(self.slot_count(), usize::MAX);
        let (start, end) =
            self.0
                .plan
                .search(input, from, &mut locations.scratch, &mut locations.slots)?;
        locations.whole = Some((start, end));
        Some(Match { input, start, end })
    }

    /// Non-overlapping matches in leftmost-first order. Empty matches adjacent
    /// to the end of the preceding match are suppressed.
    pub fn find_iter<'h>(&self, input: &'h str) -> impl Iterator<Item = Match<'h>> {
        self.iter(input, false).map(|c| c.whole)
    }

    /// Non-overlapping matches with all participating capture groups.
    pub fn captures_iter<'h>(&self, input: &'h str) -> impl Iterator<Item = Captures<'h>> {
        self.iter(input, true)
    }

    fn iter<'h>(&self, input: &'h str, capture: bool) -> impl Iterator<Item = Captures<'h>> {
        let mut cursor = Cursor::default();
        std::iter::from_fn(move || cursor.next(self, input, capture))
    }

    /// Substrings between successive non-overlapping matches, including
    /// empty fields at the ends.
    pub fn split<'h>(&self, input: &'h str) -> impl Iterator<Item = &'h str> {
        self.splitn(input, usize::MAX)
    }

    /// Split into at most `limit` fields. The last field contains all
    /// remaining text. A zero limit returns no fields.
    pub fn splitn<'h>(&self, input: &'h str, mut limit: usize) -> impl Iterator<Item = &'h str> {
        let mut matches = self.find_iter(input);
        let mut at = 0;
        std::iter::from_fn(move || {
            limit = limit.checked_sub(1)?;
            if limit > 0
                && let Some(m) = matches.next()
            {
                let field = &input[at..m.start];
                at = m.end;
                return Some(field);
            }
            limit = 0;
            Some(&input[at..])
        })
    }

    /// Replace non-overlapping matches with the literal string, preserving
    /// dollar signs and backslashes. Borrow the input when there is no match.
    #[must_use]
    pub fn replace_literal<'h>(&self, input: &'h str, replacement: &str) -> Cow<'h, str> {
        self.rewrite(input, false, 0, |_, out| out.push_str(replacement))
    }

    /// Append one replacement per match directly into the output. The
    /// callback receives the captures and the output so far.
    pub fn replace_with<'h>(
        &self,
        input: &'h str,
        write: impl FnMut(&Captures<'h>, &mut String),
    ) -> Cow<'h, str> {
        self.rewrite(input, true, 0, write)
    }

    /// Replace the first match, expanding references as in [`Captures::expand`].
    #[must_use]
    pub fn replace<'h>(&self, input: &'h str, replacement: &str) -> Cow<'h, str> {
        self.replacen(input, 1, replacement)
    }

    /// Replace all matches, expanding references as in [`Captures::expand`].
    #[must_use]
    pub fn replace_all<'h>(&self, input: &'h str, replacement: &str) -> Cow<'h, str> {
        self.replacen(input, 0, replacement)
    }

    /// Replace up to `limit` matches. A zero limit replaces all matches.
    /// A miss borrows the input. See [`Captures::expand`] for the syntax.
    #[must_use]
    pub fn replacen<'h>(&self, input: &'h str, limit: usize, replacement: &str) -> Cow<'h, str> {
        if replacement.contains('$') {
            self.rewrite(input, true, limit, |caps, out| {
                caps.expand(replacement, out);
            })
        } else {
            self.rewrite(input, false, limit, |_, out| out.push_str(replacement))
        }
    }

    fn rewrite<'h>(
        &self,
        input: &'h str,
        capture: bool,
        mut limit: usize,
        mut write: impl FnMut(&Captures<'h>, &mut String),
    ) -> Cow<'h, str> {
        let mut cursor = Cursor::default();
        let Some(mut caps) = cursor.next(self, input, capture) else {
            return Cow::Borrowed(input);
        };
        let mut out = String::with_capacity(input.len());
        let mut at = 0;
        loop {
            out.push_str(&input[at..caps.whole.start]);
            write(&caps, &mut out);
            at = caps.whole.end;
            if limit == 1 {
                break;
            }
            limit = limit.saturating_sub(1);
            cursor.slots = caps.slots;
            let Some(next) = cursor.next(self, input, capture) else {
                break;
            };
            caps = next;
        }
        out.push_str(&input[at..]);
        Cow::Owned(out)
    }
}

#[derive(Default)]
struct Cursor {
    scratch: Scratch,
    slots: Vec<usize>,
    position: usize,
    previous: Option<usize>,
}

impl Cursor {
    #[inline]
    fn next<'h>(&mut self, regex: &Regex, input: &'h str, capture: bool) -> Option<Captures<'h>> {
        if self.position > input.len() {
            return None;
        }
        if capture {
            self.slots.resize(regex.slot_count(), usize::MAX);
        }
        loop {
            let Some((start, end)) =
                regex
                    .0
                    .plan
                    .search(input, self.position, &mut self.scratch, &mut self.slots)
            else {
                self.position = input.len() + 1;
                return None;
            };
            self.position = end;
            if start == end {
                self.position += input[end..].chars().next().map_or(1, char::len_utf8);
                if self.previous == Some(end) {
                    if self.position > input.len() {
                        return None;
                    }
                    continue;
                }
            }
            self.previous = Some(end);
            return Some(Captures {
                whole: Match { input, start, end },
                slots: std::mem::take(&mut self.slots),
                names: if capture {
                    regex.names().cloned()
                } else {
                    None
                },
            });
        }
    }
}

/// Reusable storage for capture offsets and ordered search. Each search
/// overwrites the previous result, even when switching patterns.
#[derive(Debug, Default)]
pub struct CaptureLocations {
    scratch: Scratch,
    slots: Vec<usize>,
    whole: Option<(usize, usize)>,
}

impl CaptureLocations {
    /// Byte offsets of a participating group in the most recent search.
    #[must_use]
    pub fn get(&self, index: usize) -> Option<(usize, usize)> {
        group(self.whole?, &self.slots, index)
    }
}

fn group(whole: (usize, usize), slots: &[usize], index: usize) -> Option<(usize, usize)> {
    if index == 0 {
        return Some(whole);
    }
    let offset = index.checked_mul(2)?;
    let &start = slots.get(offset)?;
    let end = slots[offset + 1];
    (start != usize::MAX && end != usize::MAX).then_some((start, end))
}

/// One participating substring.
#[derive(Clone, Copy, Debug)]
pub struct Match<'h> {
    input: &'h str,
    start: usize,
    end: usize,
}

impl<'h> Match<'h> {
    /// Inclusive starting byte.
    #[must_use]
    pub const fn start(self) -> usize {
        self.start
    }
    /// Exclusive ending byte.
    #[must_use]
    pub const fn end(self) -> usize {
        self.end
    }
    /// Half-open byte range of this match.
    #[must_use]
    pub const fn range(self) -> Range<usize> {
        self.start..self.end
    }
    /// Borrow the matched substring.
    #[must_use]
    pub fn as_str(self) -> &'h str {
        &self.input[self.range()]
    }
}

/// UTF-8 capture spans of an ordered match.
#[derive(Debug)]
pub struct Captures<'h> {
    whole: Match<'h>,
    slots: Vec<usize>,
    names: Names,
}

impl<'h> Captures<'h> {
    /// Number of groups, counting group zero.
    #[must_use]
    pub fn len(&self) -> usize {
        (self.slots.len() / 2).max(1)
    }
    /// A successful match always contains group zero.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        false
    }
    /// Return the whole match for zero, or a participating group by index.
    #[must_use]
    pub fn get(&self, index: usize) -> Option<Match<'h>> {
        let (start, end) = group((self.whole.start, self.whole.end), &self.slots, index)?;
        Some(Match {
            input: self.whole.input,
            start,
            end,
        })
    }

    /// Return a named participating group, or `None` for an unknown name.
    #[must_use]
    pub fn name(&self, name: &str) -> Option<Match<'h>> {
        let index = self
            .names
            .as_ref()?
            .iter()
            .position(|n| n.as_deref() == Some(name))?;
        self.get(index)
    }

    /// Append a replacement template with `$index`, `$name` or `${name}`
    /// expanded. Unbraced references consume ASCII letters, digits and
    /// underscores. Unknown and absent groups contribute no text. Write
    /// `$$` for one literal dollar sign.
    pub fn expand(&self, mut template: &str, out: &mut String) {
        while let Some((literal, rest)) = template.split_once('$') {
            out.push_str(literal);
            if let Some(suffix) = rest.strip_prefix('$') {
                out.push('$');
                template = suffix;
                continue;
            }
            let key;
            if let Some((name, tail)) = rest.strip_prefix('{').and_then(|s| s.split_once('}')) {
                key = name;
                template = tail;
            } else {
                let len = rest
                    .bytes()
                    .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
                    .count();
                if len == 0 {
                    out.push('$');
                    template = rest;
                    continue;
                }
                (key, template) = rest.split_at(len);
            }
            if let Some(found) = key.parse().map_or_else(|_| self.name(key), |n| self.get(n)) {
                out.push_str(found.as_str());
            }
        }
        out.push_str(template);
    }
}

/// Index a group's matched text.
///
/// # Panics
/// When the group does not exist or did not participate in the match. Use
/// [`Captures::get`] to test participation.
impl Index<usize> for Captures<'_> {
    type Output = str;
    fn index(&self, index: usize) -> &str {
        self.get(index)
            .expect("the indexed group must participate")
            .as_str()
    }
}

impl thin_rust_error::StructuredError for Error {
    thin_rust_error::error_visit! {
        Syntax { offset, reason } => "regex-syntax" {
            "offset" => ByteCount(*offset as u128),
            "reason" => Code(reason),
        },
        CompiledTooBig(bytes) => "regex-compiled-too-big" { "limit" => ByteCount(*bytes as u128) },
    }
}

impl thin_rust_error::StructuredError for MatchLimit {
    thin_rust_error::error_visit! {
        @record self { steps, requested, active_states, maximum_states } => "regex-match-limit" {
            "steps" => Unsigned(u128::from(self.steps)),
            "requested" => Unsigned(u128::from(self.requested)),
            "active_states" => Unsigned(self.active_states as u128),
            "maximum_states" => Unsigned(self.maximum_states as u128),
        }
    }
}
