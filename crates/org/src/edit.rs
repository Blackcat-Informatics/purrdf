// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Typed edits: replace, insert and remove with reparse verification.

use super::{
    Document, Edit, EditFault, Kind, NewLine, Node, OrgError, Profile, analyze, bounded_append,
};
use purrdf_lex::allocation::{Memory, Resident};
use std::ops::Range;

const BOM: &str = "\u{feff}";

/// Trailing line ending of a physical line, possibly empty.
fn ending(line: &str) -> &'static str {
    if line.ends_with("\r\n") {
        "\r\n"
    } else if line.ends_with('\n') {
        "\n"
    } else if line.ends_with('\r') {
        "\r"
    } else {
        ""
    }
}

/// The line ending at the first line break of `text`, if any.
fn first_ending(text: &str) -> Option<&'static str> {
    let at = text.find(['\n', '\r'])?;
    let rest = &text[at..];
    Some(if rest.starts_with("\r\n") {
        "\r\n"
    } else if rest.starts_with('\n') {
        "\n"
    } else {
        "\r"
    })
}

/// What an edit did, in source order, for verification after the reparse.
enum Plan<'a> {
    Insert {
        line: usize,
        under: Option<usize>,
        lines: &'a [NewLine<'a>],
        ending: &'static str,
    },
    /// A replaced line content, or a removed line when the value is none.
    Line {
        line: usize,
        value: Option<&'a str>,
    },
    Detail {
        index: usize,
        value: &'a str,
    },
}

/// Running state of the splice: output, copied-up-to offset and previous start.
struct Splice<'p, 'm, 'r> {
    result: String,
    cursor: usize,
    start: usize,
    profile: &'p Profile<'p>,
    memory: &'m mut Memory<'r, Resident>,
}

fn fail<T>(at: usize, fault: EditFault) -> Result<T, OrgError> {
    Err(OrgError::Edit(at, fault))
}

impl Document<'_> {
    fn line_start(&self, node: &Node) -> usize {
        if node.span.start == 0 && self.text.starts_with(BOM) {
            BOM.len()
        } else {
            node.span.start
        }
    }

    /// The ending that inserted lines at `offset` use: the one before it, else
    /// the first one after it, else the last one in the document, else LF.
    fn ending_at(&self, offset: usize) -> &'static str {
        let before = ending(&self.text[..offset]);
        if !before.is_empty() {
            return before;
        }
        if let Some(e) = first_ending(&self.text[offset..]) {
            return e;
        }
        self.text
            .rfind(['\n', '\r'])
            .map_or("\n", |at| ending(&self.text[..=at]))
    }

    /// Replace, insert and remove typed occurrences in source order and verify
    /// the resulting syntax.
    ///
    /// Every byte outside the edited ranges is copied unchanged, including the
    /// line endings of untouched lines. Inserted lines use the line ending that
    /// precedes them (else the first, else the last, else LF). Inserting at the
    /// end of a document whose last line has no ending first appends that
    /// ending to the last line.
    ///
    /// # Errors
    /// [`OrgError::Stale`] for a different base revision or profile. Otherwise
    /// [`OrgError::Edit`] with the occurrence ordinal and an [`EditFault`]:
    /// unknown ordinals, a kind that differs from the stated one, a line where
    /// a detail is required or the reverse, protected IDs, levels, keys and
    /// headings, line breaks in a value, overlapping or unordered edits, and
    /// any reparse that changes an untouched line, a detail, a parent or the
    /// stated kind of an edited line. [`OrgError::Limit`] reports an exceeded
    /// byte or node limit.
    pub fn edit(
        &self,
        base: &str,
        edits: &[Edit<'_>],
        profile: &Profile<'_>,
    ) -> Result<String, OrgError> {
        if base != self.id || self.profile != profile.identity {
            return Err(OrgError::Stale);
        }
        let mut resident = Resident;
        let mut memory = Memory::new(&mut resident);
        let mut plan = Vec::new();
        let mut state = Splice {
            result: String::new(),
            cursor: 0,
            start: 0,
            profile,
            memory: &mut memory,
        };
        for edit in edits {
            match *edit {
                Edit::Replace { index, kind, value } => {
                    let node = self.node(index, kind)?;
                    if value.contains(['\r', '\n']) {
                        return fail(index, EditFault::LineBreak);
                    }
                    let (range, step) = if node.line {
                        if kind == Kind::Heading {
                            return fail(index, EditFault::Protected(kind));
                        }
                        let end = node.span.end - ending(&self.text[node.span.clone()]).len();
                        (
                            self.line_start(node)..end,
                            Plan::Line {
                                line: index,
                                value: Some(value),
                            },
                        )
                    } else {
                        if matches!(kind, Kind::Id | Kind::Level | Kind::Key) {
                            return fail(index, EditFault::Protected(kind));
                        }
                        (node.span.clone(), Plan::Detail { index, value })
                    };
                    self.splice(&mut state, index, range, value)?;
                    state.memory.push(&mut plan, step)?;
                }
                Edit::Remove { index, kind } => {
                    let node = self.node(index, kind)?;
                    if !node.line {
                        return fail(index, EditFault::LineMismatch);
                    }
                    let range = self.line_start(node)..node.span.end;
                    self.splice(&mut state, index, range, "")?;
                    state.memory.push(
                        &mut plan,
                        Plan::Line {
                            line: index,
                            value: None,
                        },
                    )?;
                }
                Edit::Insert {
                    before,
                    under,
                    lines,
                } => {
                    let offset = self.insertion_point(before, under)?;
                    if lines.iter().any(|l| l.text.contains(['\r', '\n'])) {
                        return fail(before, EditFault::LineBreak);
                    }
                    let end = self.ending_at(offset);
                    let mut block = String::new();
                    if offset == self.text.len() && ending(self.text).is_empty() && offset != 0 {
                        state.memory.push_str(&mut block, end)?;
                    }
                    for line in lines {
                        state.memory.push_str(&mut block, line.text)?;
                        state.memory.push_str(&mut block, end)?;
                    }
                    self.splice(&mut state, before, offset..offset, &block)?;
                    state.memory.push(
                        &mut plan,
                        Plan::Insert {
                            line: before,
                            under,
                            lines,
                            ending: end,
                        },
                    )?;
                }
            }
        }
        let tail = &self.text[state.cursor..];
        bounded_append(&mut state.result, tail, state.profile, state.memory)?;
        let result = state.result;
        let parsed = analyze(self.source, result.as_bytes(), profile)?;
        self.verify(&parsed, &plan, &mut memory)?;
        Ok(result)
    }

    /// Whether detail `inner` lies below detail `outer` in the parent chain.
    fn descends(&self, inner: usize, outer: usize) -> bool {
        let mut at = self.nodes[inner].parent;
        while let Some(p) = at {
            if p == outer {
                return true;
            }
            if p < outer {
                return false;
            }
            at = self.nodes[p].parent;
        }
        false
    }

    fn node(&self, index: usize, kind: Kind) -> Result<&Node, OrgError> {
        let node = self
            .nodes
            .get(index)
            .ok_or(OrgError::Edit(index, EditFault::UnknownOccurrence))?;
        if node.kind != kind {
            return fail(index, EditFault::WrongKind(kind, node.kind));
        }
        Ok(node)
    }

    /// Validate an insertion target and return its byte offset.
    fn insertion_point(&self, before: usize, under: Option<usize>) -> Result<usize, OrgError> {
        let offset = if before == self.nodes.len() {
            self.text.len()
        } else {
            let node = self
                .nodes
                .get(before)
                .ok_or(OrgError::Edit(before, EditFault::UnknownOccurrence))?;
            if !node.line {
                return fail(before, EditFault::LineMismatch);
            }
            self.line_start(node)
        };
        if let Some(owner) = under {
            let node = self
                .nodes
                .get(owner)
                .ok_or(OrgError::Edit(before, EditFault::UnknownOccurrence))?;
            if !node.line {
                return fail(before, EditFault::LineMismatch);
            }
        }
        Ok(offset)
    }

    fn splice(
        &self,
        state: &mut Splice<'_, '_, '_>,
        at: usize,
        range: Range<usize>,
        value: &str,
    ) -> Result<(), OrgError> {
        if range.start < state.start {
            return fail(at, EditFault::Unordered);
        }
        if range.start < state.cursor {
            return fail(at, EditFault::Overlap);
        }
        bounded_append(
            &mut state.result,
            &self.text[state.cursor..range.start],
            state.profile,
            state.memory,
        )?;
        bounded_append(&mut state.result, value, state.profile, state.memory)?;
        state.cursor = range.end;
        state.start = range.start;
        Ok(())
    }

    /// Compare the reparse with the plan: untouched lines and details keep
    /// their kind, parent and spelling; edited and inserted lines parse as
    /// stated.
    fn verify(
        &self,
        new: &Document<'_>,
        plan: &[Plan<'_>],
        memory: &mut Memory<'_, Resident>,
    ) -> Result<(), OrgError> {
        let (old, nn) = (&self.nodes, &new.nodes);
        let mut map = Vec::new();
        for _ in old {
            memory.push(&mut map, usize::MAX)?;
        }
        let new_line = |j: usize| nn.get(j).filter(|n| n.line);
        let content = |n: &Node| {
            let text = &new.text[n.span.clone()];
            if n.span.start == 0 {
                text.strip_prefix(BOM).unwrap_or(text)
            } else {
                text
            }
        };
        let (mut e, mut j, mut i) = (0, 0, 0);
        loop {
            while let Some(Plan::Insert {
                line,
                under,
                lines,
                ending: end,
            }) = plan.get(e)
            {
                if *line != i {
                    break;
                }
                e += 1;
                let first = j;
                for wanted in *lines {
                    let Some(n) = new_line(j) else {
                        return fail(i, EditFault::Restructured);
                    };
                    let parent_ok = n.parent == under.map(|u| map[u])
                        || n.parent.is_some_and(|p| p >= first && p < j);
                    if n.kind != wanted.kind
                        || content(n).strip_prefix(wanted.text) != Some(*end)
                        || !parent_ok
                    {
                        return fail(i, EditFault::Misparsed);
                    }
                    j += 1;
                    while nn.get(j).is_some_and(|d| !d.line) {
                        j += 1;
                    }
                }
            }
            let Some(node) = old.get(i) else { break };
            let mut k = i + 1;
            while old.get(k).is_some_and(|d| !d.line) {
                k += 1;
            }
            let parent = node.parent.map(|p| map[p]);
            match plan.get(e) {
                Some(Plan::Line { line, value }) if *line == i => {
                    e += 1;
                    if let Some(value) = *value {
                        let Some(n) = new_line(j) else {
                            return fail(i, EditFault::Restructured);
                        };
                        let old_end = ending(&self.text[node.span.clone()]);
                        if n.kind != node.kind
                            || n.parent != parent
                            || content(n).strip_prefix(value) != Some(old_end)
                        {
                            return fail(i, EditFault::Misparsed);
                        }
                        map[i] = j;
                        j += 1;
                        while nn.get(j).is_some_and(|d| !d.line) {
                            j += 1;
                        }
                    }
                }
                _ => {
                    let Some(n) = new_line(j) else {
                        return fail(i, EditFault::Restructured);
                    };
                    if n.kind != node.kind || n.parent != parent {
                        return fail(i, EditFault::Restructured);
                    }
                    map[i] = j;
                    for (d, od) in old.iter().enumerate().take(k).skip(i + 1) {
                        let Some(m) = nn.get(j + d - i).filter(|m| !m.line) else {
                            return fail(d, EditFault::Restructured);
                        };
                        let relative = |p: Option<usize>, base: usize| p.map(|p| p - base);
                        if m.kind != od.kind || relative(m.parent, j) != relative(od.parent, i) {
                            return fail(d, EditFault::Restructured);
                        }
                        let found = &new.text[m.span.clone()];
                        if let Some(Plan::Detail { index, value }) = plan.get(e)
                            && *index == d
                        {
                            e += 1;
                            if found != *value {
                                return fail(d, EditFault::Misparsed);
                            }
                        } else if found != &self.text[od.span.clone()]
                            && !plan[e..].iter().any(|x| {
                                matches!(x, Plan::Detail { index, .. }
                                    if *index < k && self.descends(*index, d))
                            })
                        {
                            return fail(d, EditFault::Restructured);
                        }
                    }
                    j += k - i;
                    if nn.get(j).is_some_and(|d| !d.line) {
                        return fail(i, EditFault::Restructured);
                    }
                }
            }
            i = k;
        }
        if j != nn.len() || e != plan.len() {
            return fail(old.len(), EditFault::Restructured);
        }
        Ok(())
    }
}
