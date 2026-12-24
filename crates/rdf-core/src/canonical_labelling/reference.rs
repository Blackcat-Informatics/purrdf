// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The reference engine: the definition written for clarity.
//!
//! Partitions are ordered maps from colour to cell; every split, label and key
//! is computed exactly as the definition states it, with no shortcut beyond
//! the twin test of the search-free run. A component the search-free run
//! cannot label is searched by exploring every child of every branching call.
//! Calls recurse on the machine stack; the depth is at most the number of
//! nodes of the component.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use super::budget::{Meter, per_item, rounds};
use super::certificate::{Certificate, Entry, entry_of};
use super::lines::{Leaf, LineSet, Tok};
use super::walk::{
    Kind, Map, Relation, Walk, Witnesses, carries, nodes_below, tied_exchanges, twin_tests,
};
use super::{
    COMPONENT_CONTEXT, Component, ComponentRecord, Factor, FactorKind, FailureDiagnostic,
    FailureRecord, Halt, Identity, Labelled, Placement, Quantity, Refusal, StatisticsRecord, Units,
    bits, canonical_line_hasher, digest_of,
};
use crate::FastMap;
use crate::{StopSignal, governor::is_stopped};

/// The reference engine's own limit on the limited units of a search.
pub const ENGINE_LIMIT: u64 = 1 << 34;

/// Evidence from the reference labeller on one admitted fold.
///
/// Node indices in the partitions and entry tokens identify the sources
/// of `lines`. The canonical positions are in `labelled.placements`.
#[derive(Debug)]
#[non_exhaustive]
pub struct FoldInspection {
    /// The admitted lines, including all generated term records.
    pub lines: LineSet,
    /// The reference labelling of those lines.
    pub labelled: Labelled,
    /// Charges by kind in the limited walk.
    pub walk: super::WalkTotals,
    /// Admitted weight of this input in bytes.
    pub weight: u64,
    /// Node cells after fresh refinement, grouped by input component in
    /// discovery order. Cells follow colour order within a component.
    pub fresh_cells: Vec<Vec<Vec<usize>>>,
}

/// A token of an admitted line before canonical positions are assigned.
/// Constant bytes borrow their encoding from the admitted fold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceToken<'a> {
    /// A structural tag byte.
    Tag(u8),
    /// The annotation count.
    Count(u64),
    /// The number of record terms.
    Length(u64),
    /// An encoded constant or record payload.
    Constant(&'a [u8]),
    /// A node index in the original line set.
    Node(usize),
}

impl FoldInspection {
    /// Visit the admitted lines and their tokens in source order.
    pub fn source_entries(
        &self,
    ) -> impl ExactSizeIterator<Item = impl ExactSizeIterator<Item = SourceToken<'_>>> {
        self.lines.lines.iter().map(|line| {
            line.iter().map(|token| match *token {
                Tok::Tag(tag) => SourceToken::Tag(tag),
                Tok::Count(n) => SourceToken::Count(n),
                Tok::Len(n) => SourceToken::Length(n),
                Tok::Const(id) => SourceToken::Constant(&self.lines.consts[id]),
                Tok::Blank(id) => SourceToken::Node(id),
            })
        })
    }
}

/// Inspect a bounded fold with the reference engine. The input contract
/// of [`super::label_fold`] applies. The callback receives the input and
/// digest of each scoped blank and nested term hashed during lowering.
/// Earlier callbacks remain observable if a later step fails.
///
/// Use this diagnostic on small inputs. It explores every searched child,
/// retains the initial partitions and can recurse once per component node.
/// The two capacity bounds apply to the size and weight of this one fold.
/// The reference walk uses the engine limit in `limits`, independently
/// of read credit.
///
/// # Errors
/// Returns a fold admission, source or labelling error as for
/// [`super::label_fold`]. Returns [`super::ViewError::Storage`] when
/// the initial partitions cannot be retained.
pub fn inspect_fold<'a, R: super::FoldRecord>(
    lines: impl Iterator<Item = super::FoldLine>,
    records: impl Iterator<Item = R> + Clone,
    lookup: impl Fn(usize) -> Option<super::FoldTerm<'a>>,
    limits: super::FoldLabelling,
    maximum_lines: u64,
    maximum_bytes: u64,
    mut hashed: impl FnMut(&[u8], [u8; 32]),
) -> Result<FoldInspection, super::ViewError<R::Error>> {
    let mut capacity = super::LabellingCapacity::new(maximum_lines, maximum_bytes);
    let lines =
        super::fold_input::lower_fold(lines, records, lookup, limits, &mut capacity, |bytes| {
            let digest = super::nested::nested_term_digest(bytes);
            hashed(bytes, digest);
            digest
        })?;
    let mut fresh_cells = Vec::new();
    let (labelled, _, walk) = walk_with_partitions(
        &lines,
        limits.limit.get(),
        false,
        false,
        None,
        super::view::lift_halt,
        |runs| {
            use purrdf_lex::allocation::{Memory, Resident};
            fresh_cells = Memory::new(&mut Resident)
                .try_map(runs, |run, memory| {
                    memory.try_map(run.pair.sides[0].cells.values(), |cell, memory| {
                        memory.collect(cell.iter().map(|&local| run.comp.nodes[local]))
                    })
                })
                .map_err(super::ViewError::Storage)?;
            Ok(())
        },
    )?;
    Ok(FoldInspection {
        lines,
        labelled,
        walk: walk.totals(),
        weight: capacity.total(),
        fresh_cells,
    })
}

/// A top component in local indices.
pub(crate) struct Comp {
    /// Global node index of each local node.
    pub(crate) nodes: Vec<usize>,
    /// Global line index of each local line.
    pub(crate) lines: Vec<usize>,
    /// Per local line, the local node of each blank occurrence, walk order.
    pub(crate) occ: Vec<Vec<usize>>,
    /// Per local node, the distinct local lines holding it, ascending.
    pub(crate) node_lines: Vec<Vec<usize>>,
    /// Per local line, the distinct local nodes it holds, ascending.
    pub(crate) line_nodes: Vec<Vec<usize>>,
}

/// One side of a pair of ordered partitions: colour to cell.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Side {
    cells: BTreeMap<u64, Vec<usize>>,
    colour: FastMap<usize, u64>,
}

impl Side {
    fn new(cells: impl IntoIterator<Item = Vec<usize>>) -> Self {
        let mut side = Self {
            cells: BTreeMap::new(),
            colour: FastMap::default(),
        };
        let mut c = 0;
        for cell in cells {
            for &v in &cell {
                side.colour.insert(v, c);
            }
            let size = cell.len() as u64;
            side.cells.insert(c, cell);
            c += size;
        }
        side
    }

    /// The cells in colour order, restricted to `keep`, re-offset.
    fn restrict(&self, keep: &BTreeSet<usize>) -> Self {
        Self::new(self.cells.values().filter_map(|cell| {
            let kept: Vec<usize> = cell.iter().copied().filter(|v| keep.contains(v)).collect();
            (!kept.is_empty()).then_some(kept)
        }))
    }
}

/// The node side (0) and the line side (1).
#[derive(Clone, Debug, PartialEq, Eq)]
struct Pair {
    sides: [Side; 2],
}

type Queue = BTreeSet<(usize, u64)>;

/// The result path of one call, with what the record and positions need.
#[derive(Clone, Debug)]
pub(crate) struct Tree {
    pub(crate) rule: u8,
    pub(crate) p: u64,
    pub(crate) n_k: u64,
    /// The nodes fixed (by the call, or by its chosen child) and their path
    /// positions.
    pub(crate) fixed: Vec<(usize, u64)>,
    pub(crate) nested: Vec<Self>,
    pub(crate) cert: Certificate,
    /// Branching calls: the target cell, the attaining count and the rule
    /// of the chosen child.
    pub(crate) target: Vec<usize>,
    pub(crate) attaining: u64,
    pub(crate) child_rule: u8,
    /// Units of the fixing (and of the chosen child's refinement).
    pub(crate) units: Units,
    /// Traced searches only: every child of a branching call, in ascending
    /// source order, and whether the target cell is one twin class.
    pub(crate) children: Vec<ChildTrace>,
    pub(crate) one_twin_class: bool,
    /// Children of a branching call stopped by the strict stop on `s` and on
    /// `E` (10.4). Always zero from the reference engine, which explores every
    /// child.
    pub(crate) stopped_s: u64,
    pub(crate) stopped_e: u64,
}

impl Tree {
    /// A call that took rule 1 or 2 (or a child, which takes one of them).
    pub(crate) fn of_child(child: Child, p: u64, n_k: u64) -> Self {
        Self {
            rule: child.rule,
            p,
            n_k,
            fixed: child.fixed,
            nested: child.nested,
            cert: child.cert,
            target: Vec::new(),
            attaining: 0,
            child_rule: 0,
            units: child.units,
            children: Vec::new(),
            one_twin_class: false,
            stopped_s: 0,
            stopped_e: 0,
        }
    }
}

/// One refinement step as the worked examples print it: the partitions in
/// colour order (local nodes and local lines) and the queue after the step.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "a trace is read only by the tests that render the worked examples"
    )
)]
#[derive(Clone, Debug)]
pub(crate) struct Step {
    pub(crate) kind: StepKind,
    pub(crate) nodes: Vec<Vec<usize>>,
    pub(crate) lines: Vec<Vec<usize>>,
    pub(crate) queue: Vec<(usize, u64)>,
}

/// What a [`Step`] did.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "a trace is read only by the tests that render the worked examples"
    )
)]
#[derive(Clone, Copy, Debug)]
pub(crate) enum StepKind {
    /// The fresh start, before REFINE.
    Start,
    /// Steps 1 and 2 of individualising a local node.
    Indiv(usize),
    /// A processed queue pair `(side, colour)`.
    Pop(usize, u64),
}

/// One child of a branching call in a traced search.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "a trace is read only by the tests that render the worked examples"
    )
)]
#[derive(Clone, Debug)]
pub(crate) struct ChildTrace {
    /// The individualised local node.
    pub(crate) v: usize,
    /// Its refinement.
    pub(crate) steps: Vec<Step>,
    /// The child as a rule 1 or rule 2 call.
    pub(crate) tree: Tree,
}

/// A traced top component: its fresh refinement and its call structure.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "a trace is read only by the tests that render the worked examples"
    )
)]
#[derive(Clone, Debug)]
pub(crate) struct ComponentTrace {
    /// Global node index of each local node.
    pub(crate) nodes: Vec<usize>,
    /// Global line index of each local line.
    pub(crate) lines: Vec<usize>,
    /// The fresh start and its REFINE.
    pub(crate) steps: Vec<Step>,
    /// The call structure, every child of every branching call included.
    pub(crate) tree: Tree,
}

impl Pair {
    fn step(&self, kind: StepKind, queue: &Queue) -> Step {
        Step {
            kind,
            nodes: self.sides[0].cells.values().cloned().collect(),
            lines: self.sides[1].cells.values().cloned().collect(),
            queue: queue.iter().copied().collect(),
        }
    }
}

/// What stopped a call.
pub(crate) enum Stop {
    /// The search-free run met a target cell that is not one twin class.
    Failed,
    /// The engine's limit tripped.
    Limit,
    /// The caller's stop signal was set.
    Stopped,
    /// A debit of the labelling credit failed.
    Exhausted,
}

/// A completed child of a call: what its fixing and nested calls produced.
#[derive(Clone)]
pub(crate) struct Child {
    pub(crate) fixed: Vec<(usize, u64)>,
    pub(crate) nested: Vec<Tree>,
    pub(crate) cert: Certificate,
    pub(crate) rule: u8,
    pub(crate) units: Units,
}

/// How a call is run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    /// The search-free run of 7.10: one child at a branching call, after the
    /// twin tests of its target cell; charged to no walk.
    SearchFree,
    /// A call of the walk of 8.3: every charge the walk makes is made here.
    Walked,
    /// A call the walk does not charge (below a skipped or a stopped child),
    /// explored for the result alone.
    Unwalked,
}

/// A call's tree and, for a call of the walk, the maps it owns (`OWN` of
/// step 5, (K3)).
struct Called {
    tree: Tree,
    own: Vec<Map>,
}

/// A fixing computed and not yet nested (6.2): what the walk charges and
/// decides on before the nested calls run.
struct Fixing<'a> {
    fixed: Vec<(usize, u64)>,
    fixed_now: Vec<Option<u64>>,
    entries: Vec<Entry>,
    /// Whether no node remains free.
    discrete: bool,
    /// The free components of the remainder, ascending by smallest source.
    components: Vec<(&'a [u8], BTreeSet<usize>, BTreeSet<usize>)>,
    /// FIX (its split included) and ENTRIES.
    units: Units,
    /// The charge for the split of the remainder (8.1(c)).
    split: u64,
}

impl Fixing<'_> {
    fn s(&self) -> u64 {
        self.fixed.len() as u64
    }

    /// FIX-SUM: the units (c) without the split, with the units (d).
    const fn fix_sum(&self) -> u64 {
        (self.units.fix - self.split).saturating_add(self.units.entries)
    }
}

/// The labelling of one top component.
struct Engine<'a> {
    set: &'a LineSet,
    comp: &'a Comp,
    /// Engine figure: units over the calls explored.
    explored: Units,
    /// Engine figure: twin units of the search-free run (8.1(f)).
    twin_units: u64,
    /// The walk while this component's step 2 runs; between steps, a walk
    /// that charges nothing.
    walk: Walk,
    /// `TW`: the twin classes of the tests of the walk, kept over the walk of
    /// the component and separate from those of the search-free run.
    tw: Classes,
    /// Whether the children the walk skips or stops are explored too, for a
    /// result computed over every child (the oracle).
    explore_all: bool,
    /// The identity on the nodes of the component, scratch of the map check.
    image: Vec<usize>,
    /// Record refinement steps and every child (traced searches only).
    tracing: bool,
    /// Comparison units (8.1(e)) of the method the examples state: children
    /// against the best so far, nested calls by insertion sort.
    comparison_units: u64,
    /// The twin test and the twin classes found, persisted over the component.
    twin: TwinTest,
    failures: Vec<(u64, u64, usize)>,
    /// The caller's stop signal, polled at each call.
    stop: Option<&'a dyn StopSignal>,
}

impl<'a> Engine<'a> {
    /// The label of the incidence of node `u` and line `l`: its free
    /// occurrence numbers, where `fixed` marks the nodes that are not free.
    fn label(&self, fixed: &[Option<u64>], u: usize, l: usize) -> Vec<u64> {
        let mut out = Vec::new();
        let mut number = 0;
        for &x in &self.comp.occ[l] {
            if fixed[x].is_some() {
                continue;
            }
            if x == u {
                out.push(number);
            }
            number += 1;
        }
        out
    }

    /// The incidences of vertex `x` of side `side` in the call.
    fn neighbours<'b>(
        &'b self,
        side: usize,
        x: usize,
        fixed: &'b [Option<u64>],
    ) -> impl Iterator<Item = usize> + 'b {
        let list = if side == 0 {
            &self.comp.node_lines[x]
        } else {
            &self.comp.line_nodes[x]
        };
        list.iter()
            .copied()
            .filter(move |&y| side == 0 || fixed[y].is_none())
    }

    fn incidence_label(&self, fixed: &[Option<u64>], side: usize, x: usize, y: usize) -> Vec<u64> {
        if side == 0 {
            self.label(fixed, x, y)
        } else {
            self.label(fixed, y, x)
        }
    }

    /// `KEY(x, W)`.
    fn key(
        &self,
        fixed: &[Option<u64>],
        side: usize,
        x: usize,
        w: &BTreeSet<usize>,
    ) -> Vec<Vec<u64>> {
        let mut key: Vec<Vec<u64>> = self
            .neighbours(side, x, fixed)
            .filter(|y| w.contains(y))
            .map(|y| self.incidence_label(fixed, side, x, y))
            .collect();
        key.sort();
        key
    }

    /// `SPLIT(X, W)` with the queue rule.
    fn split(
        &self,
        pair: &mut Pair,
        queue: &mut Queue,
        fixed: &[Option<u64>],
        side: usize,
        c: u64,
        w: &BTreeSet<usize>,
    ) {
        let cell = pair.sides[side].cells[&c].clone();
        let mut groups: BTreeMap<Vec<Vec<u64>>, Vec<usize>> = BTreeMap::new();
        for &x in &cell {
            groups
                .entry(self.key(fixed, side, x, w))
                .or_default()
                .push(x);
        }
        if groups.len() < 2 {
            return;
        }
        let mut fragments = Vec::new();
        let mut colour = c;
        let sd = &mut pair.sides[side];
        for (_, members) in groups {
            for &x in &members {
                sd.colour.insert(x, colour);
            }
            let size = members.len() as u64;
            fragments.push((colour, size));
            sd.cells.insert(colour, members);
            colour += size;
        }
        apply_queue_rule(queue, side, c, &fragments);
    }

    /// REFINE until the queue is empty; returns the units read. A traced
    /// refinement records each pop in `steps`.
    fn refine(
        &self,
        pair: &mut Pair,
        queue: &mut Queue,
        fixed: &[Option<u64>],
        mut steps: Option<&mut Vec<Step>>,
    ) -> u64 {
        let mut units = 0;
        let vertices = pair.sides[0].colour.len() + pair.sides[1].colour.len();
        let mut pops = 0usize;
        while let Some((side, c)) = queue.pop_first() {
            pops += 1;
            let w: BTreeSet<usize> = pair.sides[side].cells[&c].iter().copied().collect();
            let other = 1 - side;
            let mut listed = BTreeSet::new();
            for &x in &w {
                for y in self.neighbours(side, x, fixed) {
                    units += self.incidence_label(fixed, side, x, y).len() as u64;
                    let colour = pair.sides[other].colour[&y];
                    if pair.sides[other].cells[&colour].len() >= 2 {
                        listed.insert(colour);
                    }
                }
            }
            for colour in listed {
                self.split(pair, queue, fixed, other, colour, &w);
            }
            if let Some(steps) = steps.as_deref_mut() {
                steps.push(pair.step(StepKind::Pop(side, c), queue));
            }
        }
        debug_assert!(pops <= 2 * vertices, "at most 2V pops in one REFINE");
        units
    }

    /// Individualise node `v` and refine; returns the units read.
    fn individualise(
        &self,
        pair: &mut Pair,
        fixed: &[Option<u64>],
        v: usize,
        mut steps: Option<&mut Vec<Step>>,
    ) -> u64 {
        let side = &mut pair.sides[0];
        let c = side.colour[&v];
        let mut rest = side.cells[&c].clone();
        rest.retain(|&x| x != v);
        for &x in &rest {
            side.colour.insert(x, c + 1);
        }
        let size = rest.len() as u64;
        side.cells.insert(c, vec![v]);
        side.cells.insert(c + 1, rest);
        let mut queue = Queue::new();
        apply_queue_rule(&mut queue, 0, c, &[(c, 1), (c + 1, size)]);
        if let Some(steps) = steps.as_deref_mut() {
            steps.push(pair.step(StepKind::Indiv(v), &queue));
        }
        self.refine(pair, &mut queue, fixed, steps)
    }

    /// FIX the singleton node cells of `pair` and form the entries (6.2), and
    /// find the free components of the remainder with the charge for their
    /// split. Nothing is nested yet: the walk charges and decides first.
    fn fix(&self, pair: &Pair, lines: &[usize], p: u64, constants: &[Option<u64>]) -> Fixing<'a> {
        let mut fixed_now = constants.to_vec();
        let mut fixed = Vec::new();
        for cell in pair.sides[0].cells.values() {
            if let [v] = cell.as_slice() {
                let q = p + fixed.len() as u64;
                fixed_now[*v] = Some(q);
                fixed.push((*v, q));
            }
        }
        let s = fixed.len() as u64;
        let mut units = Units::default();
        // The complete lines are counted first, so the entries take one
        // allocation of their final length and the certificate holds no
        // spare capacity.
        let complete = lines
            .iter()
            .filter(|&&l| self.comp.occ[l].iter().all(|&x| fixed_now[x].is_some()))
            .count();
        let mut entries = Vec::with_capacity(complete);
        for &l in lines {
            // A line is complete when every occurrence has a path position.
            let positions: Option<Vec<u64>> =
                self.comp.occ[l].iter().map(|&x| fixed_now[x]).collect();
            if let Some(positions) = positions {
                let entry = entry_of(self.set, self.comp.lines[l], &positions);
                units.entries += 1 + (entry.encoding().len() as u64).div_ceil(8);
                entries.push(entry);
            }
        }
        entries.sort();
        let removed_incidences: u64 = fixed
            .iter()
            .map(|&(v, _)| self.comp.node_lines[v].len() as u64)
            .sum();
        units.fix += s + entries.len() as u64 + removed_incidences;
        // The free components of the remainder.
        let free: Vec<usize> = pair.sides[0]
            .cells
            .values()
            .filter(|cell| cell.len() >= 2)
            .flatten()
            .copied()
            .collect();
        let found = self.components_of(&free, &fixed_now);
        let mut split = 0;
        if found.len() >= 2 {
            let sizes: Vec<u64> = found
                .iter()
                .map(|(n, l)| (n.len() + l.len()) as u64)
                .collect();
            let largest = sizes.iter().copied().max().unwrap_or(0);
            split = sizes.iter().sum::<u64>() - largest;
            units.fix += split;
        }
        // Each nested call with the smallest source identifier of its nodes,
        // in the order in which the walk runs them (step 3(a)).
        let mut components: Vec<(&'a [u8], BTreeSet<usize>, BTreeSet<usize>)> = found
            .into_iter()
            .map(|(nodes, lines)| {
                let smallest = nodes
                    .iter()
                    .map(|&v| self.source_of(v))
                    .min()
                    .unwrap_or_default();
                (smallest, nodes, lines)
            })
            .collect();
        components.sort_by(|a, b| a.0.cmp(b.0));
        Fixing {
            fixed,
            fixed_now,
            entries,
            discrete: free.is_empty(),
            components,
            units,
            split,
        }
    }

    /// NEST: run the nested calls of `fixing` one after the other in ascending
    /// order of their smallest source identifier, then order them (6.4). A
    /// call of the walk also returns the maps it carries (step 5, (K3)): the
    /// maps its nested calls own and the exchanges of its tied nested calls.
    fn nest(
        &mut self,
        pair: &Pair,
        fixing: Fixing<'a>,
        p: u64,
        mode: Mode,
    ) -> Result<(Child, Vec<Map>), Stop> {
        let Fixing {
            fixed,
            fixed_now,
            entries,
            discrete,
            components,
            units,
            ..
        } = fixing;
        let s = fixed.len() as u64;
        let mut sourced: Vec<Tree> = Vec::with_capacity(components.len());
        let mut carried = Vec::new();
        let mut failed = false;
        for (_, nodes, lines) in components {
            let inherited = Pair {
                sides: [
                    pair.sides[0].restrict(&nodes),
                    pair.sides[1].restrict(&lines),
                ],
            };
            let lines: Vec<usize> = lines.into_iter().collect();
            match self.call(&inherited, &lines, p + s, &fixed_now, mode) {
                Ok(called) => {
                    carried.extend(called.own);
                    sourced.push(called.tree);
                }
                Err(Stop::Failed) => failed = true,
                Err(halt @ (Stop::Limit | Stop::Stopped | Stop::Exhausted)) => return Err(halt),
            }
        }
        if failed {
            return Err(Stop::Failed);
        }
        // Ascending by certificate, equal certificates by smallest source
        // (6.4, M2): an insertion sort, stable over the source order in which
        // the calls ran, whose certificate comparisons are counted.
        let mut nested: Vec<Tree> = Vec::with_capacity(sourced.len());
        for tree in sourced {
            let mut at = nested.len();
            while at > 0 && self.compare(&nested[at - 1].cert, &tree.cert) == Ordering::Greater {
                at -= 1;
            }
            nested.insert(at, tree);
        }
        if mode == Mode::Walked {
            carried.extend(tied_exchanges(&nested));
        }
        let cert = Certificate {
            s,
            entries,
            nested: nested.iter().map(|t| t.cert.clone()).collect(),
        };
        let rule = if discrete { 1 } else { 2 };
        Ok((
            Child {
                fixed,
                nested,
                cert,
                rule,
                units,
            },
            carried,
        ))
    }

    /// The order of two certificates (6.3), counting comparison units
    /// (8.1(e)): per pair of entries one unit for `m` and, when the values of
    /// `m` are equal, one per eight bytes of one encoding read up to the first
    /// differing byte, or the whole encoding when the two are equal.
    fn compare(&mut self, a: &Certificate, b: &Certificate) -> Ordering {
        let order = a.s.cmp(&b.s);
        if order != Ordering::Equal {
            return order;
        }
        for (x, y) in a.entries.iter().zip(&b.entries) {
            self.comparison_units += 1;
            let order = x.m().cmp(&y.m());
            if order != Ordering::Equal {
                return order;
            }
            let read = x
                .encoding()
                .iter()
                .zip(y.encoding())
                .position(|(p, q)| p != q)
                .map_or_else(|| x.encoding().len(), |i| i + 1);
            self.comparison_units += (read as u64).div_ceil(8);
            let order = x.encoding().cmp(y.encoding());
            if order != Ordering::Equal {
                return order;
            }
        }
        let order = a.entries.len().cmp(&b.entries.len());
        if order != Ordering::Equal {
            return order;
        }
        for (x, y) in a.nested.iter().zip(&b.nested) {
            let order = self.compare(x, y);
            if order != Ordering::Equal {
                return order;
            }
        }
        a.nested.len().cmp(&b.nested.len())
    }

    /// The connected components of `free` through lines, with the lines that
    /// hold at least one of their nodes.
    fn components_of(
        &self,
        free: &[usize],
        fixed: &[Option<u64>],
    ) -> Vec<(BTreeSet<usize>, BTreeSet<usize>)> {
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for &start in free {
            if !seen.insert(start) {
                continue;
            }
            let mut nodes = BTreeSet::from([start]);
            let mut lines = BTreeSet::new();
            let mut stack = vec![start];
            while let Some(u) = stack.pop() {
                for &l in &self.comp.node_lines[u] {
                    lines.insert(l);
                    for &x in &self.comp.line_nodes[l] {
                        if fixed[x].is_none() && seen.insert(x) {
                            nodes.insert(x);
                            stack.push(x);
                        }
                    }
                }
            }
            out.push((nodes, lines));
        }
        out
    }

    fn source_of(&self, v: usize) -> &'a [u8] {
        self.set.source(self.comp.nodes[v])
    }

    /// A charge of the walk.
    fn charge(&mut self, kind: Kind, units: u64) -> Result<(), Stop> {
        self.walk.charge(kind, units)
    }

    /// The one charge of a fixing that survives: its FIX-SUM and its SPLIT.
    fn charge_fixing(&mut self, fixing: &Fixing<'_>) -> Result<(), Stop> {
        self.walk.charge_fixing(fixing.fix_sum(), fixing.split)
    }

    /// Individualise `v` in a copy of `pair` and refine (step 3(b)(ii)).
    fn individualised(
        &mut self,
        pair: &Pair,
        constants: &[Option<u64>],
        v: usize,
    ) -> (Pair, u64, Vec<Step>) {
        let mut child_pair = pair.clone();
        let mut steps = Vec::new();
        let refine = self.individualise(
            &mut child_pair,
            constants,
            v,
            self.tracing.then_some(&mut steps),
        );
        self.explored.refine = self.explored.refine.saturating_add(refine);
        (child_pair, refine, steps)
    }

    /// The child of `v`, explored whole: its refinement, fixing and nested
    /// calls, run in `mode`; no charge of the walk is made at this level.
    fn explore_child(
        &mut self,
        pair: &Pair,
        lines: &[usize],
        p: u64,
        constants: &[Option<u64>],
        v: usize,
        mode: Mode,
    ) -> Result<(Child, Vec<Step>), Stop> {
        let (child_pair, refine, steps) = self.individualised(pair, constants, v);
        let fixing = self.fix(&child_pair, lines, p, constants);
        self.explored = self.explored.saturating_add(fixing.units);
        let (mut child, _) = self.nest(&child_pair, fixing, p, mode)?;
        child.units.refine += refine;
        Ok((child, steps))
    }

    /// A completed child of a branching call: traced, and compared with the
    /// best. The best is replaced only by a strictly smaller certificate, so in
    /// ascending source order it ends as the attaining child of smallest source
    /// identifier, the chosen child (M1, Lemma M (iv)).
    fn consider(
        &mut self,
        best: &mut Best,
        child: Child,
        v: usize,
        steps: Vec<Step>,
        at: (u64, u64),
    ) {
        if self.tracing {
            best.children.push(ChildTrace {
                v,
                steps,
                tree: Tree::of_child(child.clone(), at.0, at.1),
            });
        }
        let order = match &best.child {
            None => Ordering::Less,
            Some(b) => self.compare(&child.cert, &b.cert),
        };
        match order {
            Ordering::Less => {
                best.attaining = 1;
                best.child = Some(child);
            }
            Ordering::Equal => best.attaining += 1,
            Ordering::Greater => {}
        }
    }

    /// Relate the members of the target cell that a known map moves onto one
    /// another, when the map passes its check against the call (step 5).
    /// Whether it passed; a map that fails is dropped whole.
    fn relate_by(
        &mut self,
        relation: &mut Relation,
        pair: &Pair,
        lines: &[usize],
        target: &[usize],
        map: &[(usize, usize)],
    ) -> bool {
        let index = |x: usize| target.iter().position(|&t| t == x);
        let checked = carries(
            self.set,
            self.comp,
            &self.twin,
            lines,
            |x| pair.sides[0].colour.contains_key(&x),
            |x| index(x).is_some(),
            map,
            &mut self.image,
        );
        if checked {
            for &(x, y) in map {
                if let (Some(i), Some(j)) = (index(x), index(y)) {
                    relation.relate(i, j);
                }
            }
        }
        checked
    }

    /// A call on the component of `pair` with argument `p` and constants.
    fn call(
        &mut self,
        pair: &Pair,
        lines: &[usize],
        p: u64,
        constants: &[Option<u64>],
        mode: Mode,
    ) -> Result<Called, Stop> {
        if is_stopped(self.stop) {
            return Err(Stop::Stopped);
        }
        let n_k = pair.sides[0].colour.len() as u64;
        let has_singleton = pair.sides[0].cells.values().any(|cell| cell.len() == 1);
        if has_singleton {
            // Rule 1 or 2: one charge of the fixing, then the nested calls
            // (step 3(a)).
            let fixing = self.fix(pair, lines, p, constants);
            self.explored = self.explored.saturating_add(fixing.units);
            if mode == Mode::Walked {
                self.charge_fixing(&fixing)?;
            }
            let (child, own) = self.nest(pair, fixing, p, mode)?;
            return Ok(Called {
                tree: Tree::of_child(child, p, n_k),
                own,
            });
        }
        // Rule 3: the target cell is the node cell of colour 0, its members in
        // source order.
        let mut target = pair.sides[0].cells[&0].clone();
        target.sort_by(|&a, &b| self.source_of(a).cmp(self.source_of(b)));
        let mut best = Best {
            child: None,
            attaining: 0,
            children: Vec::new(),
        };
        let at = (p, n_k);
        let own = match mode {
            Mode::SearchFree => {
                let u = target[0];
                for &w in &target[1..] {
                    let (ru, rw) = (self.twin.find(u), self.twin.find(w));
                    if ru == rw {
                        continue;
                    }
                    let (passed, units) = self.twin.test(self.set, self.comp, u, w);
                    self.twin_units = self.twin_units.saturating_add(units);
                    if passed {
                        self.twin.join(ru, rw);
                    } else {
                        self.failures.push((p, target.len() as u64, u));
                        return Err(Stop::Failed);
                    }
                }
                let (child, steps) = self.explore_child(pair, lines, p, constants, u, mode)?;
                self.consider(&mut best, child, u, steps, at);
                // Every member of one twin class attains.
                best.attaining = target.len() as u64;
                Vec::new()
            }
            Mode::Unwalked => {
                for &v in &target {
                    let (child, steps) = self.explore_child(pair, lines, p, constants, v, mode)?;
                    self.consider(&mut best, child, v, steps, at);
                }
                Vec::new()
            }
            Mode::Walked => self.walked_branch(pair, lines, constants, &target, at, &mut best)?,
        };
        // INVARIANT: a target cell of rule 3 has at least two members, and its
        // first is explored in every mode (the walk never skips nor stops the
        // first visit), so a best child exists.
        let Some(child) = best.child else {
            return Err(Stop::Failed);
        };
        let one_twin_class = self.tracing
            && target[1..]
                .iter()
                .all(|&w| self.twin.is_pair(self.set, self.comp, target[0], w));
        let mut tree = Tree::of_child(child, p, n_k);
        tree.child_rule = tree.rule;
        tree.rule = 3;
        tree.target = target;
        tree.attaining = best.attaining;
        tree.children = best.children;
        tree.one_twin_class = one_twin_class;
        Ok(Called { tree, own })
    }

    /// Step 3(b): the walk of a branching call over its target cell `target`,
    /// in source order. Returns the maps the call owns: its known maps of (K2)
    /// and those its completed children carry. With `explore_all`, a child
    /// the walk skips or stops is explored on for the result, uncharged.
    fn walked_branch(
        &mut self,
        pair: &Pair,
        lines: &[usize],
        constants: &[Option<u64>],
        target: &[usize],
        at: (u64, u64),
        best: &mut Best,
    ) -> Result<Vec<Map>, Stop> {
        let p = at.0;
        let mut relation = Relation::new(target.len());
        let mut witnesses = Witnesses::new(pair.sides[0].colour.len());
        let mut own: Vec<Map> = Vec::new();
        // The certificate of the best completed child of the walk.
        let mut walk_best: Option<Certificate> = None;
        let mut tested = false;
        for (i, &v) in target.iter().enumerate() {
            // (K1) reads `TW` as it stands at the visit, after step 4.
            if tested {
                relation.twins(target, &mut self.tw);
            }
            // (i) Skip.
            if relation.skipped(i) {
                if self.explore_all {
                    let (child, steps) =
                        self.explore_child(pair, lines, p, constants, v, Mode::Unwalked)?;
                    self.consider(best, child, v, steps, at);
                }
                continue;
            }
            // (ii) REFINE and (iii) FIX.
            let (child_pair, refine, steps) = self.individualised(pair, constants, v);
            self.charge(Kind::Refine, refine)?;
            let fixing = self.fix(&child_pair, lines, p, constants);
            self.explored = self.explored.saturating_add(fixing.units);
            // (iv) and (v): the stops on `s` and on `E`.
            let stopped = walk_best
                .as_ref()
                .is_some_and(|b| match fixing.s().cmp(&b.s) {
                    Ordering::Greater => true,
                    Ordering::Equal => fixing.entries > b.entries,
                    Ordering::Less => false,
                });
            // (vi) The charge of the fixing.
            if stopped {
                self.charge(Kind::FixSum, fixing.fix_sum())?;
                if self.explore_all {
                    let (mut child, _) = self.nest(&child_pair, fixing, p, Mode::Unwalked)?;
                    child.units.refine += refine;
                    self.consider(best, child, v, steps, at);
                }
                continue;
            }
            self.charge_fixing(&fixing)?;
            // (vii) The twin tests, after the fixing of the first child and
            // before its nested calls.
            if !tested {
                let units = twin_tests(
                    &self.twin,
                    self.set,
                    self.comp,
                    &mut self.tw,
                    target,
                    &mut |_| Ok(()),
                )?;
                self.charge(Kind::Twin, units)?;
                tested = true;
            }
            // (viii) The nested calls; the child is completed.
            let (mut child, carried) = self.nest(&child_pair, fixing, p, Mode::Walked)?;
            child.units.refine += refine;
            let by_position: Vec<usize> = nodes_below(&child.fixed, p, &child.nested)
                .into_iter()
                .map(|(_, node)| node)
                .collect();
            let known = witnesses.complete(&child.cert, by_position);
            for map in known.into_iter().chain(carried) {
                if self.relate_by(&mut relation, pair, lines, target, &map) {
                    own.push(map);
                }
            }
            // (ix) The best of the walk.
            if walk_best.as_ref().is_none_or(|b| child.cert < *b) {
                walk_best = Some(child.cert.clone());
            }
            self.consider(best, child, v, steps, at);
        }
        Ok(own)
    }
}

/// The children of a branching call over those explored: the best, the
/// number that equal it, and their traces.
struct Best {
    child: Option<Child>,
    attaining: u64,
    children: Vec<ChildTrace>,
}

/// The fragments of a split cell that go to the queue (5.5 of the
/// definition): all of them when the split cell is already queued, otherwise
/// all but the largest, which is the one of smallest colour among the largest.
/// The one home of the rule, for every engine.
pub(crate) fn fragments_to_queue<C: Copy + Ord, S: Copy + Ord>(
    split_is_queued: bool,
    fragments: &[(C, S)],
) -> impl Iterator<Item = C> {
    let largest = fragments
        .iter()
        .copied()
        .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
        .map(|f| f.0);
    fragments
        .iter()
        .map(|&(colour, _)| colour)
        .filter(move |&colour| split_is_queued || Some(colour) != largest)
}

fn apply_queue_rule(queue: &mut Queue, side: usize, c: u64, fragments: &[(u64, u64)]) {
    for colour in fragments_to_queue(queue.contains(&(side, c)), fragments) {
        queue.insert((side, colour));
    }
}

/// The twin test of 7.10 over the lines of one top component, and the twin
/// classes found so far, kept for the whole component (a union-find). Both
/// engines test through it.
pub(crate) struct TwinTest {
    classes: Classes,
    /// The component's lines as typed values.
    lines: FastMap<Box<[Tok]>, ()>,
    /// The start charge of each line of the component (8.1(a)).
    start_charge: Vec<u64>,
}

/// A union-find over `0..n` with path halving.
pub(crate) struct Classes {
    parent: Vec<usize>,
    /// The joins made so far: the version of the partition.
    unions: u64,
}

impl Classes {
    pub(crate) fn new(n: usize) -> Self {
        Self {
            parent: (0..n).collect(),
            unions: 0,
        }
    }

    /// The number of joins made, which changes exactly when the partition does.
    pub(crate) const fn unions(&self) -> u64 {
        self.unions
    }

    /// The representative of `x`'s class, halving the path on the way up.
    pub(crate) fn find(&mut self, mut x: usize) -> usize {
        while self.parent[x] != x {
            self.parent[x] = self.parent[self.parent[x]];
            x = self.parent[x];
        }
        x
    }

    /// Join the class of representative `other` into that of `into`.
    pub(crate) fn join(&mut self, into: usize, other: usize) {
        self.parent[other] = into;
        self.unions += 1;
    }
}

impl TwinTest {
    pub(crate) fn new(set: &LineSet, comp: &Comp, start_charge: Vec<u64>) -> Self {
        Self {
            classes: Classes::new(comp.nodes.len()),
            lines: comp
                .lines
                .iter()
                .map(|&l| (set.lines[l].clone(), ()))
                .collect(),
            start_charge,
        }
    }

    /// The class representative of local node `x`.
    pub(crate) fn find(&mut self, x: usize) -> usize {
        self.classes.find(x)
    }

    /// Join the class of representative `into` with that of `other`.
    pub(crate) fn join(&mut self, into: usize, other: usize) {
        self.classes.join(into, other);
    }

    /// The twin test of local nodes `u` and `w` and its twin units (7.10,
    /// 8.1(f)): a test, passing or failing, costs the start charge of every
    /// line that holds `u` or `w`; the outcome and the order of the lines play
    /// no part. The units depend on the pairs tested, hence on the source
    /// order.
    pub(crate) fn test(&self, set: &LineSet, comp: &Comp, u: usize, w: usize) -> (bool, u64) {
        (self.is_pair(set, comp, u, w), self.units(comp, u, w))
    }

    /// The twin units of testing `u` and `w`: the start charge of every line
    /// that holds either.
    pub(crate) fn units(&self, comp: &Comp, u: usize, w: usize) -> u64 {
        let mut holding: Vec<usize> = comp.node_lines[u]
            .iter()
            .chain(&comp.node_lines[w])
            .copied()
            .collect();
        holding.sort_unstable();
        holding.dedup();
        holding
            .iter()
            .fold(0u64, |sum, &l| sum.saturating_add(self.start_charge[l]))
    }

    /// Whether the component holds a line of exactly these tokens.
    pub(crate) fn holds(&self, tokens: &[Tok]) -> bool {
        self.lines.contains_key(tokens)
    }

    /// Whether exchanging `u` and `w` maps the lines of the component onto
    /// themselves (Lemma TW (a): each line holding either has its image).
    pub(crate) fn is_pair(&self, set: &LineSet, comp: &Comp, u: usize, w: usize) -> bool {
        let (gu, gw) = (comp.nodes[u], comp.nodes[w]);
        comp.node_lines[u]
            .iter()
            .chain(&comp.node_lines[w])
            .all(|&l| {
                let image: Box<[Tok]> = set.lines[comp.lines[l]]
                    .iter()
                    .map(|t| match *t {
                        Tok::Blank(b) if b == gu => Tok::Blank(gw),
                        Tok::Blank(b) if b == gw => Tok::Blank(gu),
                        other => other,
                    })
                    .collect();
                self.lines.contains_key(&image)
            })
    }
}

/// The root of each node of `set`: two nodes of one line share a root, and a
/// root is its own root.
fn joined_nodes(set: &LineSet) -> Vec<usize> {
    fn find(parent: &mut [usize], mut x: usize) -> usize {
        while parent[x] != x {
            parent[x] = parent[parent[x]];
            x = parent[x];
        }
        x
    }
    let mut parent: Vec<usize> = (0..set.nodes.len()).collect();
    for l in 0..set.lines.len() {
        let mut first = None;
        for b in set.occurrences(l) {
            match first {
                None => first = Some(b),
                Some(a) => {
                    let (ra, rb) = (find(&mut parent, a), find(&mut parent, b));
                    if ra != rb {
                        parent[rb] = ra;
                    }
                }
            }
        }
    }
    for x in 0..parent.len() {
        parent[x] = find(&mut parent, x);
    }
    parent
}

/// The number of top components of `set`.
pub(crate) fn component_count(set: &LineSet) -> usize {
    joined_nodes(set)
        .iter()
        .enumerate()
        .filter(|&(x, &parent)| x == parent)
        .count()
}

/// The top components of `set`, each with its nodes in node order.
pub(crate) fn top_components(set: &LineSet) -> Vec<Comp> {
    let parent = joined_nodes(set);
    let mut index: BTreeMap<usize, usize> = BTreeMap::new();
    let mut comps: Vec<(Vec<usize>, Vec<usize>)> = Vec::new();
    for (b, &root) in parent.iter().enumerate() {
        let next = comps.len();
        let i = *index.entry(root).or_insert(next);
        if i == comps.len() {
            comps.push((Vec::new(), Vec::new()));
        }
        comps[i].0.push(b);
    }
    for l in 0..set.lines.len() {
        if let Some(b) = set.occurrences(l).next() {
            let i = index[&parent[b]];
            comps[i].1.push(l);
        }
    }
    comps
        .into_iter()
        .map(|(nodes, lines)| {
            let local: FastMap<usize, usize> =
                nodes.iter().enumerate().map(|(i, &g)| (g, i)).collect();
            let occ: Vec<Vec<usize>> = lines
                .iter()
                .map(|&l| set.occurrences(l).map(|b| local[&b]).collect())
                .collect();
            let mut node_lines = vec![Vec::new(); nodes.len()];
            let mut line_nodes = Vec::with_capacity(lines.len());
            for (j, o) in occ.iter().enumerate() {
                let mut distinct = o.clone();
                distinct.sort_unstable();
                distinct.dedup();
                for &u in &distinct {
                    node_lines[u].push(j);
                }
                line_nodes.push(distinct);
            }
            Comp {
                nodes,
                lines,
                occ,
                node_lines,
                line_nodes,
            }
        })
        .collect()
}

/// A sum in the allowance: it saturates at `2^64 - 1` (7.10), where it means
/// that the engine's own limit never trips; nothing is refused for it.
pub(crate) const fn add(a: u64, b: u64) -> u64 {
    a.saturating_add(b)
}

/// A product in the allowance, saturating like [`add`].
pub(crate) const fn mul(a: u64, b: u64) -> u64 {
    a.saturating_mul(b)
}

/// The part of a component's record known before any search.
pub(crate) struct Static {
    /// The record with its static fields and the START units filled.
    pub(crate) record: ComponentRecord,
    /// The start charge of each local line.
    pub(crate) start: Vec<u64>,
    /// `W`: the sum over lines of distinct nodes times start charge.
    pub(crate) w: u64,
}

/// The static part of a component's record and its allowance.
pub(crate) fn static_record(set: &LineSet, comp: &Comp) -> Result<Static, Refusal> {
    let n = comp.nodes.len() as u64;
    let m = comp.lines.len() as u64;
    let o: u64 = comp.occ.iter().map(|x| x.len() as u64).sum();
    let incidences: u64 = comp.line_nodes.iter().map(|x| x.len() as u64).sum();
    let mut line_bytes = 0u64;
    let mut start = Vec::with_capacity(comp.lines.len());
    let mut w = 0u64;
    for (j, &l) in comp.lines.iter().enumerate() {
        let b = set.free_len(l);
        line_bytes = line_bytes.checked_add(b).ok_or(Refusal::Width {
            quantity: Quantity::Length,
        })?;
        let c = 1 + b.div_ceil(8);
        start.push(c);
        w = add(w, mul(comp.line_nodes[j].len() as u64, c));
    }
    // `S` and `W` belong to the allowance and saturate with it.
    let s = start.iter().fold(0, |s, &c| add(s, c));
    let v = n + m;
    let bv = bits(v);
    let mut allowance = mul(2, s);
    allowance = add(allowance, o);
    allowance = add(allowance, mul(mul(2, o), bv));
    allowance = add(allowance, incidences);
    allowance = add(allowance, mul(v, bv));
    allowance = add(allowance, mul(4, w));
    let record = ComponentRecord {
        blank_nodes: n,
        lines: m,
        label_elements: o,
        incidences,
        line_bytes,
        forest: incidences + 1 == n + m,
        allowance,
        units: Units {
            start: s,
            ..Units::default()
        },
        ..ComponentRecord::default()
    };
    Ok(Static { record, start, w })
}

/// The fresh start of a top component, refined.
fn fresh_pair(engine: &Engine<'_>, mut steps: Option<&mut Vec<Step>>) -> (Pair, u64) {
    let comp = engine.comp;
    let free = vec![None; comp.nodes.len()];
    let mut by_encoding: BTreeMap<Vec<u8>, Vec<usize>> = BTreeMap::new();
    for (j, &l) in comp.lines.iter().enumerate() {
        let mut enc = Vec::new();
        engine.set.encode(l, |_| Leaf::Free, &mut enc);
        by_encoding.entry(enc).or_default().push(j);
    }
    let mut pair = Pair {
        sides: [
            Side::new([(0..comp.nodes.len()).collect::<Vec<_>>()]),
            Side::new(by_encoding.into_values()),
        ],
    };
    let mut queue = Queue::new();
    for (side, part) in pair.sides.iter().enumerate() {
        for &c in part.cells.keys() {
            queue.insert((side, c));
        }
    }
    if let Some(steps) = steps.as_deref_mut() {
        steps.push(pair.step(StepKind::Start, &queue));
    }
    let units = engine.refine(&mut pair, &mut queue, &free, steps);
    (pair, units)
}

/// The record fields read along the result path.
pub(crate) fn path_record(
    tree: &Tree,
    depth: u64,
    branching: u64,
    record: &mut ComponentRecord,
) -> Option<()> {
    match tree.rule {
        1 => record.calls.discrete += 1,
        2 => record.calls.nest += 1,
        _ => {
            record.calls.branch += 1;
            match tree.child_rule {
                1 => record.chosen_children.discrete += 1,
                _ => record.chosen_children.nest += 1,
            }
            record.target_sizes.push(tree.target.len() as u64);
            record.attaining.push(tree.attaining);
        }
    }
    let branching = branching + u64::from(tree.rule == 3);
    record.nesting_depth = record.nesting_depth.max(depth);
    record.branching_depth = record.branching_depth.max(branching);
    record.units = record.units.checked_add(Units {
        start: 0,
        ..tree.units
    })?;
    if !tree.nested.is_empty() {
        record.nestings.push(classes(&tree.nested));
    }
    for nested in &tree.nested {
        path_record(nested, depth + 1, branching, record)?;
    }
    Some(())
}

/// The multiplicities of the runs of equal certificate among ordered calls.
fn classes(nested: &[Tree]) -> Vec<u64> {
    let mut out: Vec<u64> = Vec::new();
    for (i, t) in nested.iter().enumerate() {
        if i > 0 && nested[i - 1].cert == t.cert {
            if let Some(last) = out.last_mut() {
                *last += 1;
            }
        } else {
            out.push(1);
        }
    }
    out
}

/// `process(X, e)` of the factorisation list.
pub(crate) fn process(tree: &Tree, e: u64, out: &mut Vec<Factor>) {
    if tree.rule == 3 && tree.attaining >= 2 {
        out.push(Factor {
            kind: FactorKind::Attain,
            value: tree.attaining,
            exponent: e,
        });
    }
    let mut i = 0;
    while i < tree.nested.len() {
        let mut k = 1;
        while i + k < tree.nested.len() && tree.nested[i + k].cert == tree.nested[i].cert {
            k += 1;
        }
        if k >= 2 {
            out.push(Factor {
                kind: FactorKind::Sym,
                value: k as u64,
                exponent: e,
            });
            process(&tree.nested[i], e * k as u64, out);
        } else {
            process(&tree.nested[i], e, out);
        }
        i += k;
    }
}

/// Merge equal `(kind, value)` and sort.
pub(crate) fn merge_factors(mut factors: Vec<Factor>) -> Vec<Factor> {
    factors.sort();
    let mut out: Vec<Factor> = Vec::new();
    for f in factors {
        match out.last_mut() {
            Some(last) if last.kind == f.kind && last.value == f.value => {
                last.exponent += f.exponent;
            }
            _ => out.push(f),
        }
    }
    out
}

/// Final positions of the nodes of a result path, by local node, over a heap
/// work list: the depth of the path costs no machine stack.
pub(crate) fn positions(tree: &Tree, o: u64, out: &mut [u64]) {
    let mut work = vec![(tree, o)];
    while let Some((tree, o)) = work.pop() {
        for &(v, q) in &tree.fixed {
            out[v] = o + (q - tree.p);
        }
        let s = tree.fixed.len() as u64;
        let mut t = 0;
        for nested in &tree.nested {
            work.push((nested, o + s + t));
            t += nested.n_k;
        }
    }
}

/// One top component: its search-free run, then its step of the walk.
struct Run<'a> {
    engine: Engine<'a>,
    comp: &'a Comp,
    pair: Pair,
    fresh_units: u64,
    record: ComponentRecord,
    w: u64,
    smallest_node: usize,
    tree: Option<Tree>,
    /// The fresh start and its REFINE, when traced.
    steps: Vec<Step>,
}

impl<'a> Run<'a> {
    /// The fresh start of `comp`, refined, with the record fields it fixes.
    fn new(
        set: &'a LineSet,
        comp: &'a Comp,
        stat: Static,
        tracing: bool,
        stop: Option<&'a dyn StopSignal>,
    ) -> Self {
        let Static {
            mut record,
            start,
            w,
        } = stat;
        let mut engine = Engine {
            set,
            comp,
            explored: Units::default(),
            twin_units: 0,
            walk: Walk::default(),
            tw: Classes::new(comp.nodes.len()),
            explore_all: false,
            image: (0..comp.nodes.len()).collect(),
            tracing,
            comparison_units: 0,
            twin: TwinTest::new(set, comp, start),
            failures: Vec::new(),
            stop,
        };
        let mut steps = Vec::new();
        let (pair, fresh_units) = fresh_pair(&engine, tracing.then_some(&mut steps));
        let sizes: Vec<usize> = pair.sides[0].cells.values().map(Vec::len).collect();
        record.singled_out = sizes.iter().filter(|&&s| s == 1).count() as u64;
        record.unsettled = record.blank_nodes - record.singled_out;
        record.largest_cell = sizes
            .iter()
            .copied()
            .filter(|&s| s >= 2)
            .max()
            .map(|s| s as u64);
        record.units.refine = fresh_units;
        engine.explored.start = record.units.start;
        engine.explored.refine = fresh_units;
        let smallest_node = (0..comp.nodes.len())
            .min_by(|&a, &b| engine.source_of(a).cmp(engine.source_of(b)))
            .unwrap_or(0);
        Self {
            engine,
            comp,
            pair,
            fresh_units,
            record,
            w,
            smallest_node,
            tree: None,
            steps,
        }
    }

    /// The top call in `mode`.
    fn top_call(&mut self, mode: Mode) -> Result<Tree, Stop> {
        let lines: Vec<usize> = (0..self.comp.lines.len()).collect();
        let constants = vec![None; self.comp.nodes.len()];
        self.engine
            .call(&self.pair, &lines, 0, &constants, mode)
            .map(|called| called.tree)
    }
}

impl ComponentRun for Run<'_> {
    fn search_free(&mut self) -> Result<(), Stop> {
        match self.top_call(Mode::SearchFree) {
            Ok(tree) => {
                self.tree = Some(tree);
                Ok(())
            }
            Err(Stop::Failed) => Ok(()),
            Err(halt) => Err(halt),
        }
    }

    /// A component the walk labels is labelled by exploring every child, the
    /// walk charging only what it charges; one it does not label keeps the
    /// figures of its search-free run.
    fn walk(&mut self, walk: Walk, explore_all: bool) -> (Walk, Result<(), Stop>) {
        let saved = (self.engine.explored, self.engine.comparison_units);
        self.engine.walk = walk;
        self.engine.explore_all = explore_all;
        let result = self
            .engine
            .charge(Kind::Start, self.record.units.start)
            .and_then(|()| self.engine.charge(Kind::Refine, self.fresh_units))
            .and_then(|()| self.top_call(Mode::Walked));
        let outcome = result.map(|tree| {
            if explore_all {
                self.tree = Some(tree);
            } else {
                (self.engine.explored, self.engine.comparison_units) = saved;
            }
        });
        (std::mem::take(&mut self.engine.walk), outcome)
    }

    fn failures(&self) -> Vec<FailureDiagnostic> {
        failure_diagnostics(
            self.engine.set,
            self.comp,
            &self.record,
            self.smallest_node,
            &self.engine.failures,
        )
    }

    fn is_labelled(&self) -> bool {
        self.tree.is_some()
    }

    fn source(&self) -> &[u8] {
        self.engine.source_of(self.smallest_node)
    }

    fn blank_nodes(&self) -> u64 {
        self.record.blank_nodes
    }

    fn finish(mut self) -> Result<Option<Labelling>, Refusal> {
        let Some(tree) = self.tree.take() else {
            return Ok(None);
        };
        let parts = LabellingParts {
            smallest_node: self.smallest_node,
            twin_units: self.engine.twin_units,
            w: self.w,
            steps: self.steps,
            comparison_units: self.engine.comparison_units,
            explored: self.engine.explored,
        };
        finish_labelling(self.record, tree, parts).map(Some)
    }
}

/// What the labelling of one top component yields.
pub(crate) struct Labelling {
    pub(crate) tree: Tree,
    pub(crate) record: ComponentRecord,
    pub(crate) identity: [u8; 32],
    pub(crate) smallest_node: usize,
    pub(crate) twin_units: u64,
    pub(crate) w: u64,
    pub(crate) steps: Vec<Step>,
    pub(crate) comparison_units: u64,
    /// Units over the calls the engine explored on this component.
    pub(crate) explored: Units,
    /// Children stopped on `s` and on `E` at the branching calls of the
    /// result path (10.4).
    pub(crate) stopped: (u64, u64),
}

/// The record fields of the result path, the group order and the identity.
pub(crate) fn finish_labelling(
    mut record: ComponentRecord,
    tree: Tree,
    parts: LabellingParts,
) -> Result<Labelling, Refusal> {
    path_record(&tree, 0, 0, &mut record).ok_or(UNITS_WIDTH)?;
    let mut factors = Vec::new();
    process(&tree, 1, &mut factors);
    record.group_order = merge_factors(factors);
    let identity = digest_of(COMPONENT_CONTEXT, &tree.cert.encoding());
    let mut stopped = (0, 0);
    let mut pending = vec![&tree];
    while let Some(call) = pending.pop() {
        stopped.0 += call.stopped_s;
        stopped.1 += call.stopped_e;
        pending.extend(&call.nested);
    }
    Ok(Labelling {
        stopped,
        tree,
        record,
        identity,
        smallest_node: parts.smallest_node,
        twin_units: parts.twin_units,
        w: parts.w,
        steps: parts.steps,
        comparison_units: parts.comparison_units,
        explored: parts.explored,
    })
}

/// What an engine reports besides the tree and the record of a component.
pub(crate) struct LabellingParts {
    pub(crate) smallest_node: usize,
    pub(crate) twin_units: u64,
    pub(crate) w: u64,
    pub(crate) steps: Vec<Step>,
    pub(crate) comparison_units: u64,
    pub(crate) explored: Units,
}

/// The top components of a set with their static records and the allowance.
pub(crate) struct Prepared {
    pub(crate) comps: Vec<Comp>,
    pub(crate) statics: Vec<Static>,
    /// `A`, including the charge of the split into top components.
    pub(crate) allowance: u64,
    /// The charge of the split into top components (8.1(c)).
    pub(crate) split_charge: u64,
}

/// The components of `set` with their static parts, the allowance first so
/// that a width refusal precedes any search.
pub(crate) fn prepare(set: &LineSet) -> Result<Prepared, Refusal> {
    let comps = top_components(set);
    let mut allowance = 0u64;
    let mut statics = Vec::with_capacity(comps.len());
    let mut split_sizes = Vec::with_capacity(comps.len());
    for comp in &comps {
        let stat = static_record(set, comp)?;
        allowance = add(allowance, stat.record.allowance);
        split_sizes.push((comp.nodes.len() + comp.lines.len()) as u64);
        statics.push(stat);
    }
    let split_charge = if split_sizes.len() >= 2 {
        split_sizes.iter().sum::<u64>() - split_sizes.iter().copied().max().unwrap_or(0)
    } else {
        0
    };
    allowance = add(allowance, split_charge);
    Ok(Prepared {
        comps,
        statics,
        allowance,
        split_charge,
    })
}

/// A sum of the units of the result path past 64 bits (7.11).
pub(crate) const UNITS_WIDTH: Refusal = Refusal::Width {
    quantity: Quantity::Units,
};

/// Label an admitted set with the reference engine. `force_search` skips the
/// search-free run and searches every component (a test of their agreement).
///
/// # Errors
/// `width` when the allowance overflows; `limit` when the walk of 8.3 carries
/// its running total above `max(limit, A)`.
pub(crate) fn label_set(
    set: &LineSet,
    limit: u64,
    force_search: bool,
) -> Result<Labelled, Refusal> {
    label_traced(set, limit, force_search, false, None)
        .map(|(labelled, _)| labelled)
        .map_err(Halt::expect_refusal)
}

/// [`label_set`], and with `tracing` the refinement steps and every child of
/// every branching call of each top component, in the order of 7.3.
///
/// # Errors
/// As [`label_set`]; [`Halt::Stopped`] when `stop` is set, polled before the
/// first call and at every call.
pub(crate) fn label_traced(
    set: &LineSet,
    limit: u64,
    force_search: bool,
    tracing: bool,
    stop: Option<&dyn StopSignal>,
) -> Result<(Labelled, Vec<ComponentTrace>), Halt> {
    label_walked(set, limit, force_search, tracing, stop)
        .map(|(labelled, traces, _)| (labelled, traces))
}

/// [`label_traced`] with the walk of 8.3 that decided the outcome.
///
/// # Errors
/// As [`label_traced`].
pub(crate) fn label_walked(
    set: &LineSet,
    limit: u64,
    force_search: bool,
    tracing: bool,
    stop: Option<&dyn StopSignal>,
) -> Result<(Labelled, Vec<ComponentTrace>, Walk), Halt> {
    walk_with_partitions(
        set,
        limit,
        force_search,
        tracing,
        stop,
        std::convert::identity,
        |_| Ok(()),
    )
}

fn walk_with_partitions<E>(
    set: &LineSet,
    limit: u64,
    force_search: bool,
    tracing: bool,
    stop: Option<&dyn StopSignal>,
    lift: fn(Halt) -> E,
    fresh: impl FnOnce(&[Run<'_>]) -> Result<(), E>,
) -> Result<(Labelled, Vec<ComponentTrace>, Walk), E> {
    if is_stopped(stop) {
        return Err(lift(Halt::Stopped));
    }
    let Prepared {
        comps,
        statics,
        allowance,
        split_charge,
    } = prepare(set).map_err(|e| lift(Halt::Refused(e)))?;
    let runs: Vec<Run<'_>> = comps
        .iter()
        .zip(statics)
        .map(|(comp, stat)| Run::new(set, comp, stat, tracing, stop))
        .collect();
    fresh(&runs)?;
    drive(
        set,
        &comps,
        runs,
        (allowance, split_charge),
        limit,
        force_search,
        tracing,
        None,
    )
    .map_err(lift)
    .map(|(assembly, traces, walk)| (assembly.into_labelled(set), traces, walk))
}

/// One top component of an engine: its search-free run, then its step of the
/// walk.
pub(crate) trait ComponentRun {
    /// The search-free run (7.10): it labels the component, or records its
    /// first failures and leaves it unlabelled. It charges no walk.
    ///
    /// # Errors
    /// [`Stop::Stopped`] when the caller's signal is set.
    fn search_free(&mut self) -> Result<(), Stop>;
    /// Step 2 of the walk on this component: START, the REFINE of its fresh
    /// start, then its top call, every charge made to `walk`, which is handed
    /// back. With `label` the walk labels the component; otherwise it runs
    /// for its charges alone, and the component keeps what its search-free run
    /// found (there the walk visits one child at each branching call, Lemma W
    /// (4)(d)).
    fn walk(&mut self, walk: Walk, label: bool) -> (Walk, Result<(), Stop>);
    /// Whether a run has labelled the component.
    fn is_labelled(&self) -> bool;
    /// The first failures recorded by the search-free run.
    fn failures(&self) -> Vec<FailureDiagnostic>;
    /// The smallest source identifier of the component.
    fn source(&self) -> &[u8];
    /// The number of nodes of the component.
    fn blank_nodes(&self) -> u64;
    /// The labelling, when the component is labelled.
    ///
    /// # Errors
    /// `width` when a sum of units of the result path passes 64 bits.
    fn finish(self) -> Result<Option<Labelling>, Refusal>;
}

/// The first failures of one component as typed values with their sources.
pub(crate) fn failure_diagnostics(
    set: &LineSet,
    comp: &Comp,
    record: &ComponentRecord,
    smallest_node: usize,
    failures: &[(u64, u64, usize)],
) -> Vec<FailureDiagnostic> {
    failures
        .iter()
        .map(|&(p, size, u)| FailureDiagnostic {
            record: FailureRecord {
                path_position: p,
                tied_cell: size,
                component_nodes: record.blank_nodes,
                component_lines: record.lines,
            },
            component_source: set.source(comp.nodes[smallest_node]).into(),
            cell_source: set.source(comp.nodes[u]).into(),
        })
        .collect()
}

/// The labelling of every top component by the runs of an engine, the one
/// order both engines follow: the search-free run on every top component
/// first, outside the walk, so that every first failure is known before the
/// walk can end (7.10); then the walk of 8.3, its charge for the split of the
/// input first and the top components in ascending order of their smallest
/// source identifier, under the limit `limit` and the allowance and split
/// charge `charges`; then the result, with the walk.
///
/// # Errors
/// The refusal `limit`, with the walk's fields, when the walk carries its
/// running total above `max(limit, A)`; `width` when a sum overflows;
/// [`Halt::Stopped`] when the caller's signal is set.
#[expect(
    clippy::too_many_arguments,
    reason = "the walk's inputs, its limits and the optional meter are each a distinct borrow or switch"
)]
pub(super) fn drive<R: ComponentRun>(
    set: &LineSet,
    comps: &[Comp],
    mut runs: Vec<R>,
    charges: (u64, u64),
    limit: u64,
    force_search: bool,
    tracing: bool,
    meter: Option<&Meter<'_>>,
) -> Result<(Assembly, Vec<ComponentTrace>, Walk), Halt> {
    let (allowance, split_charge) = charges;
    if !force_search {
        for run in &mut runs {
            // The search-free run records its failures and charges no walk, so
            // the caller's stop is the one way it ends early.
            run.search_free().map_err(|stop| match stop {
                Stop::Exhausted => Halt::Exhausted,
                _ => Halt::Stopped,
            })?;
        }
    }
    let mut failures: Vec<FailureDiagnostic> =
        runs.iter().flat_map(ComponentRun::failures).collect();
    failures.sort();
    let mut walk = Walk::new(limit, allowance, split_charge);
    let mut order: Vec<usize> = (0..runs.len()).collect();
    order.sort_by(|&a, &b| runs[a].source().cmp(runs[b].source()));
    for i in order {
        let run = &mut runs[i];
        walk.enter(run.blank_nodes());
        let label = force_search || !run.is_labelled();
        let (back, outcome) = run.walk(walk, label);
        walk = back;
        match outcome {
            Ok(()) => {}
            Err(Stop::Stopped) => return Err(Halt::Stopped),
            Err(Stop::Exhausted) => return Err(Halt::Exhausted),
            // A walked branching call always completes its first child, so no
            // call of the walk fails; a stop of the walk is its limit.
            Err(Stop::Limit | Stop::Failed) => {
                return Err(Halt::Refused(walk.refusal(
                    runs[i].source(),
                    failures.iter().map(|f| f.record).collect(),
                )));
            }
        }
    }
    let mut labellings = Vec::with_capacity(runs.len());
    for run in runs {
        // INVARIANT: every run is labelled here (the search-free run or the
        // walk labelled it), so `labellings` stays aligned with `comps`.
        if let Some(labelling) = run.finish().map_err(Halt::Refused)? {
            labellings.push(labelling);
        }
    }
    if force_search {
        failures = full_search_failures(set, comps, &labellings);
    }
    // COMPONENT-ORDER of the labelling debit schedule: after every identity is
    // formed and before the top components are ordered.
    if let Some(meter) = meter {
        let k = comps.len() as u64;
        meter
            .debit(rounds(k) * 6 * u128::from(k))
            .map_err(Halt::from)?;
    }
    let (assembly, traces) = assemble(
        set,
        comps,
        labellings,
        failures,
        allowance,
        split_charge,
        tracing,
    )?;
    // CANONICAL-LINE-SEQUENCE: after the final positions are known and before
    // any final line encoding is formed, ordered or hashed.
    if let Some(meter) = meter {
        let q = set.lines.len() as u64;
        let mut sum = 0u128;
        for line in 0..set.lines.len() {
            sum = sum.saturating_add(per_item(
                set.fixed_len(line)
                    .map_or(u128::MAX >> 4, |len| len as u128),
            ));
        }
        meter
            .debit((1 + rounds(q)).saturating_mul(sum))
            .map_err(Halt::from)?;
    }
    Ok((assembly, traces, walk))
}

/// The structural result of the search, independent of how line output is owned.
pub(super) struct Assembly {
    placements: Vec<Placement>,
    components: Vec<Component>,
    record: StatisticsRecord,
    diagnostic: Vec<FailureDiagnostic>,
    explored: Units,
    twin_units: u64,
    comparison_units: u64,
    stopped: (u64, u64),
}

impl Assembly {
    /// Placements for callers that do not retain structural evidence.
    pub(super) fn into_placements(self) -> Vec<Placement> {
        self.placements
    }

    /// The public owning result retains every encoded line in canonical order.
    pub(super) fn into_labelled(self, set: &LineSet) -> Labelled {
        let mut lines: Vec<Box<[u8]>> = (0..set.lines.len())
            .map(|line| {
                // A fixed leaf has one length at every position, so the
                // buffer is reserved once at the length the line takes.
                let mut encoded = Vec::with_capacity(set.fixed_len(line).unwrap_or(0));
                set.encode(
                    line,
                    |blank| Leaf::Fixed(self.placements[blank].position),
                    &mut encoded,
                );
                encoded.into_boxed_slice()
            })
            .collect();
        lines.sort();
        let mut digest = canonical_line_hasher(lines.len());
        for line in &lines {
            digest.update(line);
        }
        Labelled {
            placements: self.placements,
            lines,
            digest: *digest.finalize().as_bytes(),
            components: self.components,
            record: self.record,
            diagnostic: self.diagnostic,
            explored: self.explored,
            twin_units: self.twin_units,
            comparison_units: self.comparison_units,
            stopped_on_s: self.stopped.0,
            stopped_on_e: self.stopped.1,
        }
    }
}

/// Assemble components in their canonical order, placements, identities and
/// the structural record. `failures` are the first failures, ascending. The
/// certificate of each labelling moves into the result.
fn assemble(
    set: &LineSet,
    comps: &[Comp],
    mut labellings: Vec<Labelling>,
    failures: Vec<FailureDiagnostic>,
    allowance: u64,
    split_charge: u64,
    tracing: bool,
) -> Result<(Assembly, Vec<ComponentTrace>), Halt> {
    let mut explored = Units {
        fix: split_charge,
        ..Units::default()
    };
    let mut twin_units = 0;
    let mut comparison_units = 0;
    let mut stopped = (0, 0);
    for l in &labellings {
        explored = explored.saturating_add(l.explored);
        twin_units += l.twin_units;
        comparison_units += l.comparison_units;
        stopped.0 += l.stopped.0;
        stopped.1 += l.stopped.1;
    }
    // Order the top components by identity, then smallest source.
    let mut order: Vec<usize> = (0..labellings.len()).collect();
    order.sort_by(|&a, &b| {
        let (la, lb) = (&labellings[a], &labellings[b]);
        la.identity.cmp(&lb.identity).then_with(|| {
            set.source(comps[a].nodes[la.smallest_node])
                .cmp(set.source(comps[b].nodes[lb.smallest_node]))
        })
    });
    let mut placements = vec![
        Placement {
            position: 0,
            identity: Identity {
                component: [0; 32],
                local_position: 0,
                copy_index: 0,
            },
        };
        set.nodes.len()
    ];
    let mut components = Vec::with_capacity(order.len());
    let mut record = StatisticsRecord {
        top_components: comps.len() as u64,
        allowance,
        ..StatisticsRecord::default()
    };
    let mut offset = 0u64;
    let mut histogram: BTreeMap<u64, u64> = BTreeMap::new();
    let mut groups: Vec<Factor> = Vec::new();
    let mut traces = Vec::new();
    let mut totals: BTreeMap<[u8; 32], u64> = BTreeMap::new();
    for l in &labellings {
        *totals.entry(l.identity).or_default() += 1;
    }
    let mut seen: BTreeMap<[u8; 32], u64> = BTreeMap::new();
    for &i in &order {
        let (l, comp) = (&mut labellings[i], &comps[i]);
        if tracing {
            traces.push(ComponentTrace {
                nodes: comp.nodes.clone(),
                lines: comp.lines.clone(),
                steps: l.steps.clone(),
                tree: l.tree.clone(),
            });
        }
        let seen = seen.entry(l.identity).or_default();
        let copy_index = *seen;
        *seen += 1;
        let mut local = vec![0u64; comp.nodes.len()];
        positions(&l.tree, 0, &mut local);
        for (v, &lp) in local.iter().enumerate() {
            placements[comp.nodes[v]] = Placement {
                position: offset + lp,
                identity: Identity {
                    component: l.identity,
                    local_position: lp,
                    copy_index,
                },
            };
        }
        let r = &l.record;
        *histogram.entry(bits(r.blank_nodes) - 1).or_default() += 1;
        record.single_node_components += u64::from(r.blank_nodes == 1);
        record.blank_nodes += r.blank_nodes;
        record.label_elements += r.label_elements;
        record.incidences += r.incidences;
        record.singled_out += r.singled_out;
        record.unsettled += r.unsettled;
        record.blank_bearing_lines += r.lines;
        record.blank_bearing_bytes += r.line_bytes;
        record.calls.discrete += r.calls.discrete;
        record.calls.nest += r.calls.nest;
        record.calls.branch += r.calls.branch;
        record.chosen_children.discrete += r.chosen_children.discrete;
        record.chosen_children.nest += r.chosen_children.nest;
        record.units = record
            .units
            .checked_add(r.units)
            .ok_or(Halt::Refused(UNITS_WIDTH))?;
        if copy_index == 0 {
            let k = totals[&l.identity];
            record.top_multiplicities.push(k);
            if k >= 2 {
                groups.push(Factor {
                    kind: FactorKind::Sym,
                    value: k,
                    exponent: 1,
                });
            }
            let mut factors = Vec::new();
            process(&l.tree, k, &mut factors);
            groups.extend(factors);
        }
        // The positions, the trace and the factors above are the last reads
        // of the certificate, so it moves into the result and leaves an empty
        // one behind.
        let certificate = std::mem::replace(
            &mut l.tree.cert,
            Certificate {
                s: 0,
                entries: Vec::new(),
                nested: Vec::new(),
            },
        );
        components.push(Component {
            identity: l.identity,
            offset,
            nodes: comp.nodes.len() as u64,
            copy_index,
            smallest_node: comp.nodes[l.smallest_node],
            certificate,
            twin_units: l.twin_units,
            w: l.w,
        });
        offset += comp.nodes.len() as u64;
        record.components.push(l.record.clone());
    }
    record.units.fix = record
        .units
        .fix
        .checked_add(split_charge)
        .ok_or(Halt::Refused(UNITS_WIDTH))?;
    record.size_histogram = histogram.into_iter().collect();
    record.group_order = merge_factors(groups);
    record.broken_by = failures.iter().map(|f| f.record).collect();
    record.guaranteed = record.broken_by.is_empty();
    let assembly = Assembly {
        placements,
        components,
        record,
        diagnostic: failures,
        explored,
        twin_units,
        comparison_units,
        stopped,
    };
    Ok((assembly, traces))
}

/// The first failures read from the result path of a full search: branching
/// calls whose target cell is not one twin class, with no such ancestor. An
/// independent computation of `broken_by`, by pairwise transposition tests.
pub(crate) fn full_search_failures(
    set: &LineSet,
    comps: &[Comp],
    labellings: &[Labelling],
) -> Vec<FailureDiagnostic> {
    let mut out = Vec::new();
    for (comp, l) in comps.iter().zip(labellings) {
        let lines: FastMap<Box<[Tok]>, ()> = comp
            .lines
            .iter()
            .map(|&x| (set.lines[x].clone(), ()))
            .collect();
        let twins = |a: usize, b: usize| {
            comp.lines.iter().all(|&x| {
                let image: Box<[Tok]> = set.lines[x]
                    .iter()
                    .map(|t| match *t {
                        Tok::Blank(y) if y == a => Tok::Blank(b),
                        Tok::Blank(y) if y == b => Tok::Blank(a),
                        other => other,
                    })
                    .collect();
                lines.contains_key(&image)
            })
        };
        let source = |v: usize| -> Box<[u8]> { set.source(comp.nodes[v]).into() };
        let smallest = source(l.smallest_node);
        let mut stack = vec![&l.tree];
        while let Some(tree) = stack.pop() {
            if tree.rule == 3 {
                let t = &tree.target;
                let one_class = t.iter().all(|&a| {
                    t.iter()
                        .all(|&b| a == b || twins(comp.nodes[a], comp.nodes[b]))
                });
                if !one_class {
                    out.push(FailureDiagnostic {
                        record: FailureRecord {
                            path_position: tree.p,
                            tied_cell: t.len() as u64,
                            component_nodes: comp.nodes.len() as u64,
                            component_lines: comp.lines.len() as u64,
                        },
                        component_source: smallest.clone(),
                        cell_source: t.iter().map(|&v| source(v)).min().unwrap_or_default(),
                    });
                    continue;
                }
            }
            stack.extend(tree.nested.iter());
        }
    }
    out.sort();
    out
}
