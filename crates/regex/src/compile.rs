// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
//! Reverse continuation lowering. Every instruction names its successors,
//! so a counted suffix can share its exit and a loop needs one back edge.

use crate::hir::{Class, Hir, HirKind, Look, Repetition};

use crate::Error;

#[derive(Debug, Clone, Copy)]
pub(crate) enum Op {
    Accept,
    Char(char, usize),
    Class(usize, usize),
    Assert(Look, usize),
    Save(usize, usize),
    Split(usize, usize),
}

#[derive(Debug)]
pub(crate) struct Program {
    pub(crate) ops: Vec<Op>,
    pub(crate) classes: Vec<Class>,
    pub(crate) start: usize,
    pub(crate) replay: Option<Box<Replay>>,
    required: Option<(char, usize)>,
    pub(crate) witness: Option<Box<str>>,
}

// Keep the width and block map out of the common single-pass program.
#[derive(Debug)]
pub(crate) struct Replay {
    pub(crate) width: usize,
    pub(crate) live: Box<[bool]>,
}

impl Replay {
    fn plan(ops: &[Op], groups: usize, last_save: usize) -> Option<Box<Self>> {
        let width = (131_072 / ops.len()).max(2);
        if groups * 2 <= width {
            return None;
        }
        // Zero repeats retain group numbers but emit no saves. A block
        // boundary can bisect a pair, so mark each offset independently.
        let mut live = Box::default();
        if last_save != 0 {
            live = vec![false; last_save / width + 1].into_boxed_slice();
            for op in ops {
                if let Op::Save(slot, _) = *op {
                    live[slot / width] = true;
                }
            }
        }
        Some(Box::new(Self { width, live }))
    }
}

enum Task<'a> {
    Emit(&'a Hir),
    Save(usize),
    Sequence(&'a [Hir]),
    Branch(&'a [Hir], usize, bool),
    Join(usize),
    Repeat(&'a Repetition, u32, usize),
    Optional(usize, bool),
    Loop(usize, usize, &'a Repetition),
}

const fn split(greedy: bool, body: usize, exit: usize) -> Op {
    if greedy {
        Op::Split(body, exit)
    } else {
        Op::Split(exit, body)
    }
}

pub(crate) fn class_bytes(class: &Class) -> usize {
    size_of::<Class>() + size_of_val(class.ranges())
}

// A top-level concatenation must visit every literal. A bound on the
// preceding byte width makes an absent start interval provable, even when
// the earlier terms contain ambiguous repetitions.
fn required_literal(hir: &Hir) -> Option<(char, usize)> {
    let HirKind::Concat(parts) = hir.kind() else {
        return None;
    };
    let mut width = 0usize;
    let mut best = None;
    let mut longest = 0;
    for part in parts {
        if let HirKind::Literal(lit) = part.kind()
            && lit.len() > longest
        {
            best = Some((lit.chars().next()?, width));
            longest = lit.len();
        }
        width = width.saturating_add(part.maximum_len().unwrap_or(usize::MAX));
    }
    best
}

// In an unanchored Boolean search, discarding all but the final minimum
// number of leading repetitions leaves a witness for the same suffix.
// The ordered machine keeps the full repetition to select spans.
fn shortest_literal(hir: &Hir) -> Option<Box<str>> {
    let HirKind::Concat(parts) = hir.kind() else {
        return None;
    };
    let [head, tail] = parts.as_slice() else {
        return None;
    };
    let (HirKind::Repetition(rep), HirKind::Literal(suffix)) = (head.kind(), tail.kind()) else {
        return None;
    };
    let mut sub = &*rep.sub;
    while let HirKind::Capture(group) = sub.kind() {
        sub = &group.sub;
    }
    let HirKind::Literal(body) = sub.kind() else {
        return None;
    };
    let bytes = body
        .len()
        .checked_mul(rep.min as usize)?
        .checked_add(suffix.len())?;
    if bytes > 128 {
        return None;
    }
    let mut witness = String::with_capacity(bytes);
    for _ in 0..rep.min {
        witness.push_str(body);
    }
    witness.push_str(suffix);
    Some(witness.into_boxed_str())
}

impl Program {
    pub(crate) fn candidate(&self, input: &str, from: usize) -> Option<usize> {
        if input.len() - from >= 128
            && let Some((needle, width)) = self.required
        {
            let hit = input[from..].find(needle)?;
            return Some(input.ceil_char_boundary(from + hit.saturating_sub(width)));
        }
        Some(from)
    }

    pub(crate) fn lower(hir: &Hir, groups: usize, limit: usize) -> Result<Self, Error> {
        let mut program = Self {
            ops: Vec::new(),
            classes: Vec::new(),
            start: 0,
            replay: None,
            required: required_literal(hir),
            witness: shortest_literal(hir),
        };
        let mut previous_class: Option<&Class> = None;
        let mut last_save = 0;
        let mut remaining = limit;
        let mut charge = |n| {
            remaining = remaining
                .checked_sub(n)
                .ok_or(Error::CompiledTooBig(limit))?;
            Ok::<_, Error>(())
        };
        macro_rules! emit {
            ($op:expr, $extra:expr) => {{
                let op = $op;
                let extra = $extra;
                charge(size_of::<Op>().saturating_add(extra))?;
                let pc = program.ops.len();
                program.ops.push(op);
                Ok::<_, Error>(pc)
            }};
        }
        let mut next = emit!(Op::Accept, 0)?;
        let mut stack = Vec::with_capacity(8);
        stack.push(Task::Emit(hir));
        while let Some(task) = stack.pop() {
            match task {
                Task::Emit(expr) => match expr.kind() {
                    HirKind::Empty => {}
                    HirKind::Look(look) => next = emit!(Op::Assert(*look, next), 0)?,
                    HirKind::Literal(text) => {
                        for c in text.chars().rev() {
                            next = emit!(Op::Char(c, next), 0)?;
                        }
                    }
                    HirKind::Class(class) => {
                        // Repeating a class revisits the same syntax node. Share
                        // its ranges without hashing or comparing the table.
                        if previous_class.is_some_and(|last| std::ptr::eq(last, class)) {
                            next = emit!(Op::Class(program.classes.len() - 1, next), 0)?;
                        } else {
                            next =
                                emit!(Op::Class(program.classes.len(), next), class_bytes(class))?;
                            program.classes.push(class.clone());
                            previous_class = Some(class);
                        }
                    }
                    HirKind::Capture(group) => {
                        let index = group.index;
                        last_save = last_save.max(index * 2 + 1);
                        next = emit!(Op::Save(index * 2 + 1, next), 0)?;
                        stack.push(Task::Save(index * 2));
                        stack.push(Task::Emit(&group.sub));
                    }
                    HirKind::Concat(parts) => stack.push(Task::Sequence(parts)),
                    HirKind::Alternation(parts) => stack.push(Task::Branch(parts, next, false)),
                    HirKind::Repetition(rep) => {
                        if let Some(max) = rep.max {
                            stack.push(Task::Repeat(rep, max, next));
                        } else {
                            // Enter the body before the split. For a nullable
                            // star this preserves the first empty capture.
                            let loop_pc = emit!(Op::Accept, 0)?;
                            stack.push(Task::Repeat(rep, rep.min.saturating_sub(1), next));
                            stack.push(Task::Loop(loop_pc, next, rep));
                            stack.push(Task::Emit(&rep.sub));
                            next = loop_pc;
                        }
                    }
                },
                Task::Save(slot) => next = emit!(Op::Save(slot, next), 0)?,
                Task::Sequence(parts) => {
                    if let Some((part, rest)) = parts.split_last() {
                        stack.push(Task::Sequence(rest));
                        stack.push(Task::Emit(part));
                    }
                }
                Task::Branch(parts, exit, join) => {
                    if let Some((part, rest)) = parts.split_first() {
                        if !rest.is_empty() {
                            stack.push(Task::Branch(rest, exit, true));
                        }
                        if join {
                            stack.push(Task::Join(next));
                        }
                        next = exit;
                        stack.push(Task::Emit(part));
                    }
                }
                Task::Join(first) => next = emit!(Op::Split(first, next), 0)?,
                Task::Repeat(rep, count, exit) => {
                    if count > 0 {
                        stack.push(Task::Repeat(rep, count - 1, exit));
                        if count > rep.min {
                            stack.push(Task::Optional(exit, rep.greedy));
                        }
                        stack.push(Task::Emit(&rep.sub));
                    }
                }
                Task::Optional(exit, greedy) => next = emit!(split(greedy, next, exit), 0)?,
                Task::Loop(pc, exit, rep) => {
                    let choice = split(rep.greedy, next, exit);
                    program.ops[pc] = choice;
                    if rep.min == 0 {
                        next = if rep.sub.minimum_len() == 0 {
                            emit!(choice, 0)?
                        } else {
                            pc
                        };
                    }
                }
            }
        }
        program.start = next;
        program.replay = Replay::plan(&program.ops, groups, last_save);
        Ok(program)
    }
}
