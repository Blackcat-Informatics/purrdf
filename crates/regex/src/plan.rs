// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
//! Boolean specialization. A full-input run has one possible partition
//! whenever at most one count varies. Short regular programs use one bit per
//! consuming PC. Only PCs reachable without consuming a character enter the
//! closure. These reductions forget path order and never supply captures.

use crate::hir::{Class, Hir, HirKind, Look};

use crate::compile::{Op, Program, class_bytes};
use crate::{Error, pike::Scratch};

#[derive(Debug)]
pub(crate) enum Plan {
    Literal {
        text: String,
        start: bool,
        end: bool,
    },
    Runs {
        runs: Runs,
        ascii: [u128; 2],
        classes: Box<[Class]>,
    },
    Machine {
        program: Program,
        bits: Option<Box<Bits>>,
    },
}

impl Plan {
    pub(crate) fn build(hir: &Hir, groups: usize, limit: usize) -> Result<Self, Error> {
        let parts = match hir.kind() {
            HirKind::Concat(parts) => parts.as_slice(),
            _ => std::slice::from_ref(hir),
        };
        let start = matches!(
            parts.first().map(Hir::kind),
            Some(HirKind::Look(Look::Start))
        );
        let end = matches!(parts.last().map(Hir::kind), Some(HirKind::Look(Look::End)));
        let body = &parts[usize::from(start)..parts.len() - usize::from(end)];
        if let [literal] = body
            && let HirKind::Literal(text) = literal.kind()
        {
            if text.len() > limit {
                return Err(Error::CompiledTooBig(limit));
            }
            return Ok(Self::Literal {
                text: text.to_owned(),
                start,
                end,
            });
        }
        if start
            && end
            && let Some((runs, first, last)) = Runs::build(body)
        {
            if class_bytes(first).saturating_add(last.map_or(0, class_bytes)) > limit {
                return Err(Error::CompiledTooBig(limit));
            }
            let ascii = [ascii_mask(first), last.map_or(0, ascii_mask)];
            let classes: Box<[Class]> = match last {
                Some(last) => Box::from([first.clone(), last.clone()]),
                None => Box::from([first.clone()]),
            };
            return Ok(Self::Runs {
                runs,
                ascii,
                classes,
            });
        }
        let program = Program::lower(hir, groups, limit)?;
        let bits = Bits::build(&program);
        Ok(Self::Machine { program, bits })
    }

    // Direct plans can answer both span and Boolean requests without
    // constructing even an empty search frontier.
    fn direct(&self, input: &str, from: usize) -> Option<(usize, usize)> {
        match self {
            Self::Literal { text, start, end } => {
                let at = if *start {
                    if from != 0 || !input.starts_with(text) || (*end && input.len() != text.len())
                    {
                        return None;
                    }
                    0
                } else if *end {
                    if !input[from..].ends_with(text) {
                        return None;
                    }
                    input.len() - text.len()
                } else {
                    from + input[from..].find(text)?
                };
                Some((at, at + text.len()))
            }
            Self::Runs {
                runs,
                ascii,
                classes,
            } => (from == 0 && runs.test(classes, input, *ascii)).then_some((0, input.len())),
            Self::Machine { .. } => unreachable!("general programs have a separate search path"),
        }
    }

    pub(crate) fn search(
        &self,
        input: &str,
        from: usize,
        scratch: &mut Scratch,
        slots: &mut [usize],
    ) -> Option<(usize, usize)> {
        let Self::Machine { program, bits } = self else {
            // A discarded zero-repeat group never participates, even if the
            // caller reuses the slots of a different program.
            slots.fill(usize::MAX);
            return self.direct(input, from);
        };
        let from = program.candidate(input, from)?;
        if let Some(bits) = bits
            && let Some(first) = bits.first
        {
            return bits.ordered(program, first, input, from, slots, scratch);
        }
        scratch.search(program, input, from, slots)
    }

    pub(crate) fn test(&self, input: &str, from: usize) -> bool {
        if let Self::Machine { program, bits } = self {
            let Some(candidate) = program.candidate(input, from) else {
                return false;
            };
            if let Some(needle) = &program.witness {
                return input[candidate..].contains(needle.as_ref());
            }
            if let Some(bits) = bits {
                return (!bits.anchored || candidate == 0)
                    && bits
                        .test(program, &input[candidate..], |_| {
                            Ok::<_, std::convert::Infallible>(())
                        })
                        .unwrap_or_else(|never| match never {});
            }
            return Scratch::default()
                .run::<true, _>(program, input, candidate, 0, &mut [], &mut |_, _| {
                    Ok::<_, std::convert::Infallible>(())
                })
                .unwrap_or_else(|never| match never {})
                .is_some();
        }
        self.direct(input, from).is_some()
    }
}

/// Bounds for one repeated scalar predicate. The predicate is identified by
/// its index in the caller's program.
#[derive(Debug, Clone, Copy)]
pub struct Run {
    /// Index of the scalar predicate.
    pub set: usize,
    /// Minimum number of scalars.
    pub min: usize,
    /// Inclusive maximum. Use usize::MAX for an unbounded run.
    pub max: usize,
}

/// A complete string of one or two scalar runs with an unambiguous split.
#[derive(Debug, Clone, Copy)]
pub struct Runs {
    first: Run,
    last: Option<Run>,
}

impl Runs {
    /// Return a plan if at least one side of the split has fixed width.
    #[must_use]
    pub const fn new(first: Run, last: Option<Run>) -> Option<Self> {
        if let Some(last) = last
            && first.min != first.max
            && last.min != last.max
        {
            return None;
        }
        Some(Self { first, last })
    }

    /// Test the entire string. Each scalar is visited at most once, in
    /// reverse order when the suffix fixes the split.
    ///
    /// # Errors
    /// Propagates the first predicate error.
    pub fn try_match<E>(
        &self,
        input: &str,
        mut accepts: impl FnMut(usize, char) -> Result<bool, E>,
    ) -> Result<bool, E> {
        let mut chars = input.chars();
        let mut rest = self.first;
        if let Some(last) = self.last {
            let forward = self.first.min == self.first.max;
            let fixed = if forward {
                rest = last;
                self.first
            } else {
                last
            };
            for _ in 0..fixed.min {
                let Some(c) = (if forward {
                    chars.next()
                } else {
                    chars.next_back()
                }) else {
                    return Ok(false);
                };
                if !accepts(fixed.set, c)? {
                    return Ok(false);
                }
            }
        }
        let mut count = 0;
        for c in chars {
            if count == rest.max || !accepts(rest.set, c)? {
                return Ok(false);
            }
            count += 1;
        }
        Ok(count >= rest.min)
    }

    fn build(parts: &[Hir]) -> Option<(Self, &Class, Option<&Class>)> {
        fn run(part: &Hir, set: usize) -> Option<(Run, &Class)> {
            let (body, min, max) = match part.kind() {
                HirKind::Repetition(rep) => (
                    rep.sub.as_ref(),
                    rep.min as usize,
                    rep.max.map_or(usize::MAX, |m| m as usize),
                ),
                _ => (part, 1, 1),
            };
            let HirKind::Class(class) = body.kind() else {
                return None;
            };
            Some((Run { set, min, max }, class))
        }
        let [first, rest @ ..] = parts else {
            return None;
        };
        let (head, first) = run(first, 0)?;
        match rest {
            [] => Some((Self::new(head, None)?, first, None)),
            [last] => {
                let (tail, last) = run(last, 1)?;
                Some((Self::new(head, Some(tail))?, first, Some(last)))
            }
            _ => None,
        }
    }

    fn test(self, classes: &[Class], input: &str, ascii: [u128; 2]) -> bool {
        if input.is_ascii() {
            let all = |text: &[u8], mask: u128| {
                let words = [mask as u64, (mask >> 64) as u64];
                text.iter().all(|&c| {
                    words[usize::from((c >> 6) & 1)] & 1u64.wrapping_shl(u32::from(c)) != 0
                })
            };
            let bytes = input.as_bytes();
            let first = self.first;
            let Some(last) = self.last else {
                return (first.min..=first.max).contains(&bytes.len()) && all(bytes, ascii[0]);
            };
            let n = if first.min == first.max {
                first.min
            } else {
                bytes.len().saturating_sub(last.min)
            };
            return n <= bytes.len()
                && (first.min..=first.max).contains(&n)
                && (last.min..=last.max).contains(&(bytes.len() - n))
                && all(&bytes[..n], ascii[0])
                && all(&bytes[n..], ascii[1]);
        }
        // Non-ASCII input contains at least one scalar.
        if self.last.is_none() && self.first.max == usize::MAX && self.first.min <= 1 {
            return input.chars().all(|c| classes[0].contains(c));
        }
        self.try_match(input, |i, c| {
            Ok::<_, std::convert::Infallible>(if c.is_ascii() {
                ascii[i] & (1 << c as u32) != 0
            } else {
                classes[i].contains(c)
            })
        })
        .unwrap_or_else(|never| match never {})
    }
}

fn ascii_mask(class: &Class) -> u128 {
    let mask = |lo: u32, hi: u32| {
        if lo >= 128 {
            0
        } else {
            (u128::MAX << lo) & (u128::MAX >> (127 - hi.min(127)))
        }
    };
    class
        .ranges()
        .iter()
        .take_while(|&&(lo, _)| lo < 128)
        .fold(0, |m, &(a, b)| m | mask(a, b))
}

#[derive(Debug)]
pub(crate) struct Bits {
    // Two scalars with equal masks are indistinguishable to every transition.
    ascii: [u64; 128],
    after: [u64; 64],
    initial: u64,
    wide: u64,
    anchored: bool,
    final_mask: u64,
    first: Option<usize>,
}

impl Bits {
    fn build(program: &Program) -> Option<Box<Self>> {
        if program.ops.len() > 64 {
            return None;
        }
        let (start, anchored) = match program.ops[program.start] {
            Op::Assert(Look::Start, to) => (to, true),
            _ => (program.start, false),
        };
        let mut final_mask = 0;
        for (pc, op) in program.ops.iter().enumerate() {
            match op {
                Op::Assert(Look::End, 0) => final_mask |= 1 << pc,
                Op::Assert(Look::Start, _) if pc == program.start => {}
                Op::Assert(..) => return None,
                _ => {}
            }
        }
        let mut bits = Box::new(Self {
            ascii: [0; 128],
            after: [0; 64],
            initial: closure(program, start),
            wide: 0,
            anchored,
            final_mask,
            first: None,
        });
        for (pc, &op) in program.ops.iter().enumerate() {
            let bit = 1 << pc;
            let mut mark = |lo: u32, hi: u32| {
                if hi >= 128 {
                    bits.wide |= bit;
                }
                for scalar in lo..=hi.min(127) {
                    bits.ascii[scalar as usize] |= bit;
                }
            };
            let to = match op {
                Op::Char(c, to) => {
                    mark(c as u32, c as u32);
                    to
                }
                Op::Class(index, to) => {
                    for &(lo, hi) in program.classes[index].ranges() {
                        mark(lo, hi);
                        if hi >= 128 {
                            break;
                        }
                    }
                    to
                }
                _ => continue,
            };
            bits.after[pc] = closure(program, to);
        }
        bits.first = bits.one_pass(program);
        Some(bits)
    }

    // An eligible program is a sequence of mandatory scalars, saves and
    // greedy single-scalar loops. The loop and its exit must be disjoint.
    // Treat two predicates extending beyond ASCII as possibly overlapping.
    fn one_pass(&self, program: &Program) -> Option<usize> {
        let skip_saves = |mut pc| {
            while let Op::Save(_, next) = program.ops[pc] {
                pc = next;
            }
            pc
        };
        let first = skip_saves(program.start);
        if !matches!(program.ops[first], Op::Char(..) | Op::Class(..)) {
            return None;
        }
        for (pc, op) in program.ops.iter().copied().enumerate() {
            match op {
                Op::Assert(..) => return None,
                Op::Split(body, exit) => {
                    if !matches!(program.ops[body], Op::Char(_, to) | Op::Class(_, to) if to == pc)
                    {
                        return None;
                    }
                    let next = skip_saves(exit);
                    if next != 0 {
                        let pair = (1 << body) | (1 << next);
                        if !matches!(program.ops[next], Op::Char(..) | Op::Class(..))
                            || self.wide & pair == pair
                            || self.ascii.iter().any(|mask| mask & pair == pair)
                        {
                            return None;
                        }
                    }
                }
                _ => {}
            }
        }
        Some(first)
    }

    fn ordered(
        &self,
        program: &Program,
        first: usize,
        text: &str,
        mut start: usize,
        slots: &mut [usize],
        scratch: &mut Scratch,
    ) -> Option<(usize, usize)> {
        // Dead groups (for example, a zero repeat) may leave gaps.
        slots.fill(usize::MAX);
        let accepts = |pc: usize, c: char| {
            if c.is_ascii() {
                self.ascii[c as usize] & (1 << pc) != 0
            } else {
                program.consumes(pc, c)
            }
        };
        while start < text.len() {
            let mut at = start;
            let mut resume = start;
            let mut pc = program.start;
            let mut current = text[at..].chars().next();
            loop {
                let to = match program.ops[pc] {
                    Op::Save(slot, next) => {
                        if let Some(cell) = slots.get_mut(slot) {
                            *cell = at;
                        }
                        pc = next;
                        continue;
                    }
                    Op::Accept => return Some((start, at)),
                    Op::Split(body, exit) => {
                        // Stay in the run while the ASCII mask accepts. The
                        // loop has no register writes and its exit is disjoint.
                        if body == first {
                            while let Some(&byte) = text.as_bytes().get(at) {
                                if !byte.is_ascii() || self.ascii[byte as usize] & (1 << body) == 0
                                {
                                    break;
                                }
                                at += 1;
                            }
                            resume = at;
                            current = text[at..].chars().next();
                        }
                        if !current.is_some_and(|c| accepts(body, c)) {
                            pc = exit;
                            continue;
                        }
                        // The body consumes one scalar and returns here.
                        pc
                    }
                    Op::Char(_, to) | Op::Class(_, to) => {
                        if !current.is_some_and(|c| accepts(pc, c)) {
                            break;
                        }
                        to
                    }
                    Op::Assert(..) => unreachable!("one-pass programs contain no assertions"),
                };
                let c = current.expect("consuming instructions require a scalar");
                let end = at + c.len_utf8();
                // Every start inside the leading greedy run has the same
                // continuation. Keep the first possible overlapping start
                // after that run in case the remainder fails.
                if resume == at
                    && (pc == first
                        || matches!(program.ops[pc], Op::Split(body, _) if body == first)
                        || !accepts(first, c))
                {
                    resume = end;
                }
                at = end;
                pc = to;
                current = text[at..].chars().next();
            }
            if resume < at {
                // Retrying long overlapping prefixes here could be quadratic.
                return scratch.search(program, text, resume, slots);
            }
            start = if start == at {
                at + current?.len_utf8()
            } else {
                resume
            };
        }
        None
    }

    pub(crate) fn test<E>(
        &self,
        program: &Program,
        text: &str,
        mut charge: impl FnMut(u64) -> Result<(), E>,
    ) -> Result<bool, E> {
        let mut active = self.initial;
        if active & 1 != 0 {
            return Ok(true);
        }
        for c in text.chars() {
            let mut hits = active
                & if c.is_ascii() {
                    self.ascii[c as usize]
                } else {
                    self.wide
                };
            charge(u64::from(hits.count_ones().max(1)))?;
            active = if self.anchored { 0 } else { self.initial };
            while hits != 0 {
                let pc = hits.trailing_zeros() as usize;
                if c.is_ascii() || program.consumes(pc, c) {
                    active |= self.after[pc];
                }
                hits &= hits - 1;
            }
            if active & 1 != 0 {
                return Ok(true);
            }
            if active == 0 {
                return Ok(false);
            }
        }
        Ok(active & self.final_mask != 0)
    }
}

fn closure(program: &Program, start: usize) -> u64 {
    let mut pending = 1_u64 << start;
    let mut seen = 0;
    let mut out = 0;
    while pending != 0 {
        let pc = pending.trailing_zeros() as usize;
        seen |= 1 << pc;
        match program.ops[pc] {
            Op::Split(a, b) => pending |= (1 << a) | (1 << b),
            Op::Save(_, to) => pending |= 1 << to,
            _ => out |= 1 << pc,
        }
        pending &= !seen;
    }
    out
}
