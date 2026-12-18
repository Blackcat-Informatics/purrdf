// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Joint acyclicity's Horn propagation over interned source positions.

use core::cmp::Ordering;

use purrdf_lex::allocation::{Admission, Memory, StorageError};
use purrdf_lex::walk::try_sort_unstable_by;

use super::{Meter, SourcePosition, TerminationError};
use crate::clause::{ClauseAtom, DlClause};

pub(super) mod source;

type Edge = (usize, usize);

/// Packed adjacency, shared by the Horn and existential-dependency graphs.
struct Adjacency {
    offsets: Vec<usize>,
    targets: Vec<usize>,
}

struct Neighbors<'a>(&'a [usize]);

impl<'a> IntoIterator for &'a Neighbors<'_> {
    type Item = &'a usize;
    type IntoIter = core::slice::Iter<'a, usize>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

impl Adjacency {
    fn build<A: Admission + ?Sized>(
        nodes: usize,
        edges: Vec<Edge>,
        memory: &mut Memory<'_, A>,
        meter: &mut Meter<'_>,
    ) -> Result<Self, TerminationError> {
        let mut offsets = Vec::new();
        let directory = nodes.checked_add(1).ok_or(StorageError::SizeOverflow)?;
        memory.reserve(&mut offsets, directory)?;
        meter.charge(directory)?;
        offsets.resize(directory, 0);
        // Position ordinals, copy gates and pair hubs are disjoint. Each
        // connection between any two of those nodes is emitted once.
        for &(from, _) in &edges {
            meter.charge(1)?;
            offsets[from] += 1;
        }
        let mut total = 0;
        for offset in &mut offsets {
            meter.charge(1)?;
            total += *offset;
            *offset = total;
        }
        let mut targets = Vec::new();
        memory.reserve(&mut targets, total)?;
        meter.charge(total)?;
        targets.resize(total, 0);
        // Scattering backwards preserves insertion order and leaves the
        // start directory in place without a second cursor array.
        for &(from, to) in edges.iter().rev() {
            meter.charge(1)?;
            offsets[from] -= 1;
            targets[offsets[from]] = to;
        }
        memory.release_vec(edges)?;
        Ok(Self { offsets, targets })
    }

    fn row(&self, node: usize) -> &[usize] {
        &self.targets[self.offsets[node]..self.offsets[node + 1]]
    }

    fn components<A: Admission + ?Sized>(
        &self,
        memory: &mut Memory<'_, A>,
        meter: &mut Meter<'_>,
    ) -> Result<Vec<usize>, TerminationError> {
        let nodes = self.offsets.len() - 1;
        let mut rows = Vec::new();
        memory.reserve(&mut rows, nodes)?;
        for node in 0..nodes {
            meter.charge(1)?;
            rows.push(Neighbors(self.row(node)));
        }
        let index = purrdf_core::graph::scc_component_index_with_control(&rows, memory, || {
            meter.charge(1)
        })?;
        memory.release_vec(rows)?;
        Ok(index)
    }

    fn release<A: Admission + ?Sized>(
        self,
        memory: &mut Memory<'_, A>,
    ) -> Result<(), StorageError> {
        memory.release_vec(self.targets)?;
        memory.release_vec(self.offsets)
    }
}

/// Nodes with one required input are ordinary reachability (position routes
/// and disjunctions). Nodes with several inputs are conjunctions over the
/// distinct body positions of one copied variable.
struct Horn {
    edges: Adjacency,
    required: Vec<usize>,
}

#[derive(Clone, Copy, Default)]
struct Touch {
    origin: usize,
    remaining: usize,
}

/// Reused by every existential origin. Unreached cells are not cleared between
/// origins, so a sparse fixed point pays only for its visited nodes and arcs.
struct Reach {
    marks: Vec<Touch>,
    queue: Vec<usize>,
    origin: usize,
}

impl Reach {
    fn new<A: Admission + ?Sized>(
        nodes: usize,
        memory: &mut Memory<'_, A>,
        meter: &mut Meter<'_>,
    ) -> Result<Self, TerminationError> {
        meter.charge(nodes)?;
        let mut marks = Vec::new();
        memory.reserve(&mut marks, nodes)?;
        marks.resize(nodes, Touch::default());
        Ok(Self {
            marks,
            queue: Vec::new(),
            origin: 0,
        })
    }

    fn propagate<A: Admission + ?Sized>(
        &mut self,
        horn: &Horn,
        seeds: &[usize],
        memory: &mut Memory<'_, A>,
        meter: &mut Meter<'_>,
    ) -> Result<&[usize], TerminationError> {
        self.origin = self
            .origin
            .checked_add(1)
            .ok_or(StorageError::SizeOverflow)?;
        self.queue.clear();
        for &seed in seeds {
            meter.charge(1)?;
            let mark = &mut self.marks[seed];
            if mark.origin != self.origin {
                *mark = Touch {
                    origin: self.origin,
                    remaining: 0,
                };
                memory.push(&mut self.queue, seed)?;
            }
        }
        let mut head = 0;
        while let Some(&from) = self.queue.get(head) {
            head += 1;
            meter.charge(1)?;
            for &to in horn.edges.row(from) {
                meter.charge(1)?;
                let mark = &mut self.marks[to];
                if mark.origin != self.origin {
                    *mark = Touch {
                        origin: self.origin,
                        remaining: horn.required[to],
                    };
                }
                if mark.remaining != 0 {
                    mark.remaining -= 1;
                    if mark.remaining == 0 {
                        memory.push(&mut self.queue, to)?;
                    }
                }
            }
        }
        Ok(&self.queue)
    }

    fn release<A: Admission + ?Sized>(
        self,
        memory: &mut Memory<'_, A>,
    ) -> Result<(), StorageError> {
        memory.release_vec(self.queue)?;
        memory.release_vec(self.marks)
    }

    fn contains(&self, node: usize) -> bool {
        let cell = self.marks[node];
        cell.origin == self.origin && cell.remaining == 0
    }
}

const ANY: usize = 0;
const FRESH: usize = 1;

pub(super) type Constant<'a> = crate::clause::ClauseSurface<'a>;

impl crate::clause::ClauseSurface<'_> {
    pub(super) fn compare(
        &self,
        other: &Self,
        meter: &mut Meter<'_>,
    ) -> Result<Ordering, TerminationError> {
        meter.charge(1)?;
        let (bracketed, text) = self.parts();
        let (other_bracketed, other_text) = other.parts();
        let kind = bracketed.cmp(&other_bracketed);
        if !kind.is_eq() {
            return Ok(kind);
        }
        compare_name(text, other_text, meter)
    }
}

pub(super) fn compare_name(
    a: &str,
    b: &str,
    meter: &mut Meter<'_>,
) -> Result<Ordering, TerminationError> {
    meter.charge(a.len().min(b.len()).saturating_add(1))?;
    Ok(a.cmp(b))
}

pub(super) fn locate<T>(
    items: &[T],
    mut compare: impl FnMut(&T) -> Result<Ordering, TerminationError>,
) -> Result<usize, TerminationError> {
    let mut lo = 0;
    let mut hi = items.len();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if compare(&items[mid])?.is_lt() {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    Ok(lo)
}

pub(super) fn constants<'p, const N: usize, A: Admission + ?Sized>(
    program: &'p [DlClause<N>],
    memory: &mut Memory<'_, A>,
    meter: &mut Meter<'_>,
) -> Result<Vec<Constant<'p>>, TerminationError> {
    let mut values = Vec::new();
    for rule in program {
        meter.charge(1)?;
        for atom in rule.body().iter().chain(rule.head_atoms()) {
            for term in atom.terms() {
                meter.charge(1)?;
                if let Some(value) = Constant::of(term) {
                    memory.push(&mut values, value)?;
                }
            }
        }
    }
    try_sort_unstable_by(&mut values, |a, b| a.compare(b, meter))?;
    let mut distinct = 0;
    for cursor in 0..values.len() {
        if distinct == 0
            || !values[distinct - 1]
                .compare(&values[cursor], meter)?
                .is_eq()
        {
            values[distinct] = values[cursor];
            distinct += 1;
        }
    }
    values.truncate(distinct);
    Ok(values)
}

#[derive(Clone, Copy)]
struct Position<const N: usize> {
    slot: usize,
    key: [usize; N],
    mask: u16,
    node: usize,
    write: bool,
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
struct Route<const N: usize> {
    slot: usize,
    write_mask: u16,
    read_mask: u16,
    projection: [usize; N],
}

#[derive(Clone, Copy)]
struct Routed<const N: usize> {
    route: Route<N>,
    node: usize,
    write: bool,
}

#[derive(Clone, Copy)]
struct Occurrence<'p> {
    name: &'p str,
    source: SourcePosition,
    node: usize,
}

struct RuleScratch<'p> {
    constants: Vec<Constant<'p>>,
    fresh: Vec<&'p str>,
    variables: Vec<Occurrence<'p>>,
}

struct Origin {
    seeds: core::ops::Range<usize>,
    position: Option<SourcePosition>,
}

/// One conjunctive carrier of a dependency, rather than a whole rule gate.
#[derive(Clone, Copy)]
struct Carrier {
    node: usize,
    rule: usize,
    source: SourcePosition,
}

/// A packed membership bitmap with a rank checkpoint per word. Carrier
/// records stay dense, while any reached Horn node takes one word lookup
/// rather than a binary search or a full-width slot in a dense pointer table.
#[derive(Clone, Copy, Default)]
struct CarrierWord {
    present: u64,
    before: usize,
}

impl CarrierWord {
    const WIDTH: usize = u64::BITS as usize;

    fn index(words: &[Self], node: usize) -> Option<usize> {
        let word = words.get(node / Self::WIDTH)?;
        let bit = 1 << (node % Self::WIDTH);
        (word.present & bit != 0)
            .then(|| word.before + (word.present & (bit - 1)).count_ones() as usize)
    }

    fn build<A: Admission + ?Sized>(
        carriers: &[Carrier],
        memory: &mut Memory<'_, A>,
        meter: &mut Meter<'_>,
    ) -> Result<Vec<Self>, TerminationError> {
        let mut words = Vec::new();
        let len = carriers
            .last()
            .map_or(0, |entry| entry.node / Self::WIDTH + 1);
        meter.charge(len)?;
        memory.reserve(&mut words, len)?;
        words.resize(len, Self::default());
        for carrier in carriers {
            meter.charge(1)?;
            words[carrier.node / Self::WIDTH].present |= 1 << (carrier.node % Self::WIDTH);
        }
        let mut before = 0;
        for word in &mut words {
            meter.charge(1)?;
            word.before = before;
            before += word.present.count_ones() as usize;
        }
        Ok(words)
    }
}

struct Network<const N: usize> {
    required: Vec<usize>,
    arcs: Vec<Edge>,
    positions: Vec<Position<N>>,
    origins: Vec<Origin>,
    seeds: Vec<usize>,
    rule_origins: Vec<core::ops::Range<usize>>,
    carriers: Option<Vec<Carrier>>,
}

impl<const N: usize> Network<N> {
    fn new() -> Self {
        Self {
            required: Vec::new(),
            arcs: Vec::new(),
            positions: Vec::new(),
            origins: Vec::new(),
            seeds: Vec::new(),
            rule_origins: Vec::new(),
            carriers: None,
        }
    }

    fn node<A: Admission + ?Sized>(
        &mut self,
        required: usize,
        memory: &mut Memory<'_, A>,
    ) -> Result<usize, StorageError> {
        let node = self.required.len();
        memory.push(&mut self.required, required)?;
        Ok(node)
    }

    fn atom<'p, A: Admission + ?Sized>(
        &mut self,
        atom: &'p ClauseAtom<N>,
        source: SourcePosition,
        scratch: &mut RuleScratch<'p>,
        memory: &mut Memory<'_, A>,
        meter: &mut Meter<'_>,
    ) -> Result<(), TerminationError> {
        let mut key = [ANY; N];
        let mut mask = 0;
        let terms = atom.terms();
        for (slot, term) in terms.iter().enumerate() {
            meter.charge(1)?;
            if let Some(value) = Constant::of(term) {
                let id = locate(&scratch.constants, |item| item.compare(&value, meter))?;
                key[slot] = id.checked_add(2).ok_or(StorageError::SizeOverflow)?;
            } else if source.head
                && let Some(name) = term.variable()
            {
                let index = locate(&scratch.fresh, |item| compare_name(item, name, meter))?;
                if scratch.fresh.get(index).is_some_and(|item| *item == name) {
                    key[slot] = FRESH;
                }
            }
            if key[slot] != ANY {
                mask |= 1 << slot;
            }
        }
        for (slot, term) in terms.iter().enumerate() {
            meter.charge(1)?;
            if let Some(name) = term.variable() {
                let node = self.node(1, memory)?;
                let mut selected = key;
                selected[slot] = ANY;
                memory.push(
                    &mut self.positions,
                    Position {
                        slot,
                        key: selected,
                        mask: mask & !(1 << slot),
                        node,
                        write: source.head,
                    },
                )?;
                memory.push(
                    &mut scratch.variables,
                    Occurrence {
                        name,
                        source: SourcePosition { slot, ..source },
                        node,
                    },
                )?;
            }
        }
        Ok(())
    }

    fn rule<'p, A: Admission + ?Sized>(
        &mut self,
        clause: &'p DlClause<N>,
        clause_index: usize,
        rule_gate: Option<usize>,
        scratch: &mut RuleScratch<'p>,
        memory: &mut Memory<'_, A>,
        meter: &mut Meter<'_>,
    ) -> Result<(), TerminationError> {
        scratch.fresh.clear();
        scratch.variables.clear();
        for name in clause.existentials() {
            meter.charge(1)?;
            memory.push(&mut scratch.fresh, name)?;
        }
        try_sort_unstable_by(&mut scratch.fresh, |a, b| compare_name(a, b, meter))?;
        for (atom, body) in clause.body().iter().enumerate() {
            self.atom(
                body,
                SourcePosition {
                    clause: clause_index,
                    head: false,
                    disjunct: 0,
                    atom,
                    slot: 0,
                },
                scratch,
                memory,
                meter,
            )?;
        }
        for (disjunct, head) in clause.head_disjuncts().iter().enumerate() {
            for (atom, head) in head.atoms().iter().enumerate() {
                self.atom(
                    head,
                    SourcePosition {
                        clause: clause_index,
                        head: true,
                        disjunct,
                        atom,
                        slot: 0,
                    },
                    scratch,
                    memory,
                    meter,
                )?;
            }
        }
        let RuleScratch {
            fresh, variables, ..
        } = scratch;
        try_sort_unstable_by(variables, |a, b| {
            Ok::<_, TerminationError>(
                compare_name(a.name, b.name, meter)?
                    .then_with(|| a.source.head.cmp(&b.source.head))
                    .then_with(|| a.node.cmp(&b.node)),
            )
        })?;
        let mut begin = 0;
        while let Some(first) = variables.get(begin) {
            let mut end = begin + 1;
            while let Some(next) = variables.get(end) {
                if !compare_name(next.name, first.name, meter)?.is_eq() {
                    break;
                }
                end += 1;
            }
            let group = &variables[begin..end];
            let body = group.partition_point(|variable| !variable.source.head);
            if body == 0 {
                let index = locate(fresh, |name| compare_name(name, first.name, meter))?;
                if fresh.get(index).is_none_or(|name| *name != first.name) {
                    return Err(TerminationError::UnsupportedJointFragment {
                        clause: clause_index,
                    });
                }
            }
            if body != 0 && body != group.len() {
                let copy = self.node(body, memory)?;
                for source in &group[..body] {
                    meter.charge(1)?;
                    memory.push(&mut self.arcs, (source.node, copy))?;
                }
                for target in &group[body..] {
                    meter.charge(1)?;
                    memory.push(&mut self.arcs, (copy, target.node))?;
                }
                if let Some(gate) = rule_gate {
                    memory.push(&mut self.arcs, (copy, gate))?;
                    if let Some(carriers) = &mut self.carriers {
                        memory.push(
                            carriers,
                            Carrier {
                                node: copy,
                                rule: gate,
                                source: first.source,
                            },
                        )?;
                    }
                }
            }
            begin = end;
        }
        let first = self.origins.len();
        for name in clause.existentials() {
            meter.charge(1)?;
            let offset = locate(variables, |candidate| {
                compare_name(candidate.name, name, meter)
            })?;
            let start = self.seeds.len();
            let mut position = None;
            for variable in &variables[offset..] {
                if !compare_name(variable.name, name, meter)?.is_eq() {
                    break;
                }
                if variable.source.head {
                    position.get_or_insert(variable.source);
                    memory.push(&mut self.seeds, variable.node)?;
                }
            }
            memory.push(
                &mut self.origins,
                Origin {
                    seeds: start..self.seeds.len(),
                    position,
                },
            )?;
        }
        if rule_gate.is_some() {
            memory.push(&mut self.rule_origins, first..self.origins.len())?;
        }
        Ok(())
    }

    /// A write/read pair is compatible iff their common constrained
    /// coordinates agree. Each mask pair is joined through a shared vertex
    /// for its projection, so a dense Cartesian-compatible block takes
    /// linear storage and one pass, not one arc per pair.
    fn route<A: Admission + ?Sized>(
        &mut self,
        memory: &mut Memory<'_, A>,
        meter: &mut Meter<'_>,
    ) -> Result<(), TerminationError> {
        let mut masks = [[0_u16; 2]; N];
        for position in &self.positions {
            meter.charge(1)?;
            masks[position.slot][usize::from(position.write)] |= 1 << position.mask;
        }
        let mut routed = Vec::new();
        for position in &self.positions {
            meter.charge(1)?;
            let mut choices = masks[position.slot][usize::from(!position.write)];
            while choices != 0 {
                meter.charge(1)?;
                let other = u16::try_from(choices.trailing_zeros())
                    .map_err(|_| StorageError::SizeOverflow)?;
                choices &= choices - 1;
                let (write_mask, read_mask) = if position.write {
                    (position.mask, other)
                } else {
                    (other, position.mask)
                };
                let common = write_mask & read_mask;
                let projection: [usize; N] = core::array::from_fn(|slot| {
                    if common & (1 << slot) == 0 {
                        ANY
                    } else {
                        position.key[slot]
                    }
                });
                memory.push(
                    &mut routed,
                    Routed {
                        route: Route {
                            slot: position.slot,
                            write_mask,
                            read_mask,
                            projection,
                        },
                        node: position.node,
                        write: position.write,
                    },
                )?;
            }
        }
        try_sort_unstable_by(&mut routed, |a, b| {
            meter.charge(1)?;
            Ok::<_, TerminationError>(
                a.route
                    .cmp(&b.route)
                    .then_with(|| a.write.cmp(&b.write))
                    .then_with(|| a.node.cmp(&b.node)),
            )
        })?;
        let mut begin = 0;
        while let Some(first) = routed.get(begin) {
            let mut end = begin + 1;
            while let Some(next) = routed.get(end) {
                meter.charge(1)?;
                if next.route != first.route {
                    break;
                }
                end += 1;
            }
            if !first.write && routed[end - 1].write {
                let hub = self.node(1, memory)?;
                for entry in &routed[begin..end] {
                    meter.charge(1)?;
                    let arc = if entry.write {
                        (entry.node, hub)
                    } else {
                        (hub, entry.node)
                    };
                    memory.push(&mut self.arcs, arc)?;
                }
            }
            begin = end;
        }
        memory.release_vec(routed)?;
        Ok(())
    }
}

/// What the graph walker needs to prove, independently of the move engine.
#[derive(Clone, Copy)]
pub(super) enum Obligation<'a> {
    Rank,
    Check(&'a [usize]),
}

pub(super) struct JointRanks {
    pub(super) ranks: Vec<usize>,
    pub(super) origins: usize,
    pub(super) rules: usize,
    pub(super) requires_datalog_first: bool,
}

pub(super) fn verify_or_rank<const N: usize, A: Admission + ?Sized>(
    program: &[DlClause<N>],
    obligation: Obligation<'_>,
    memory: &mut Memory<'_, A>,
    meter: &mut Meter<'_>,
) -> Result<JointRanks, TerminationError> {
    solve(program, obligation, None, memory, meter)
}

/// A true blocker must establish the existential head on the exact, closed
/// frozen premise. Refusal is propagated and never converted to blocking.
pub(super) type Blocker<'a, A> = dyn FnMut(
        SourcePosition,
        SourcePosition,
        &mut Memory<'_, A>,
        &mut Meter<'_>,
    ) -> Result<bool, TerminationError>
    + 'a;

pub(super) fn solve<const N: usize, A: Admission + ?Sized>(
    program: &[DlClause<N>],
    obligation: Obligation<'_>,
    mut blocker: Option<&mut Blocker<'_, A>>,
    memory: &mut Memory<'_, A>,
    meter: &mut Meter<'_>,
) -> Result<JointRanks, TerminationError> {
    let mut scratch = RuleScratch {
        constants: constants(program, memory, meter)?,
        fresh: Vec::new(),
        variables: Vec::new(),
    };
    let mut network = Network::new();
    network.carriers = blocker.is_some().then(Vec::new);
    for clause in program {
        meter.charge(1)?;
        if !clause.existentials().is_empty() {
            network.node(1, memory)?;
        }
    }
    let rules = network.required.len();
    let mut next_gate = 0;
    for (index, clause) in program.iter().enumerate() {
        meter.charge(1)?;
        let gate = (!clause.existentials().is_empty()).then(|| {
            let gate = next_gate;
            next_gate += 1;
            gate
        });
        network.rule(clause, index, gate, &mut scratch, memory, meter)?;
    }
    memory.release_vec(scratch.variables)?;
    memory.release_vec(scratch.fresh)?;
    memory.release_vec(scratch.constants)?;
    network.route(memory, meter)?;
    let Network {
        required,
        arcs,
        positions,
        origins,
        seeds,
        rule_origins,
        carriers,
    } = network;
    memory.release_vec(positions)?;
    let horn = Horn {
        edges: Adjacency::build(required.len(), arcs, memory, meter)?,
        required,
    };

    let nodes = rules
        .checked_add(origins.len())
        .ok_or(StorageError::SizeOverflow)?;
    let mut dependency = Vec::new();
    if let Obligation::Check(ranks) = obligation
        && ranks.len() != nodes
    {
        return Err(TerminationError::RankCountMismatch {
            expected: nodes,
            found: ranks.len(),
        });
    }
    for (rule, owned) in rule_origins.iter().enumerate() {
        for origin in owned.clone() {
            meter.charge(1)?;
            prove_edge(obligation, &mut dependency, (rule, rules + origin), memory)?;
        }
    }
    let mut reach = Reach::new(horn.required.len(), memory, meter)?;
    let restricted_check = blocker.is_some() && matches!(obligation, Obligation::Check(_));
    if !restricted_check {
        for (index, origin) in origins.iter().enumerate() {
            meter.charge(1)?;
            let reached = reach.propagate(&horn, &seeds[origin.seeds.clone()], memory, meter)?;
            for &node in reached {
                meter.charge(1)?;
                if node < rules {
                    prove_edge(obligation, &mut dependency, (rules + index, node), memory)?;
                }
            }
        }
    }
    let mut plain_ranks = None;
    let ja = if blocker.is_some() && matches!(obligation, Obligation::Rank) {
        // Every surviving cycle is inside an original SCC. Keep the edge
        // directory so origins outside its cycles need not propagate twice.
        let graph = Adjacency::build(nodes, core::mem::take(&mut dependency), memory, meter)?;
        let components = graph.components(memory, meter)?;
        if cycle(&components, &rule_origins, &origins, meter)?.is_none() {
            graph.release(memory)?;
            plain_ranks = Some(components);
            None
        } else {
            for (rule, owned) in rule_origins.iter().enumerate() {
                for origin in owned.clone() {
                    meter.charge(1)?;
                    memory.push(&mut dependency, (rule, rules + origin))?;
                }
            }
            Some((graph, components))
        }
    } else {
        None
    };
    if let Some(probe) = &mut blocker
        && let Some(carriers) = carriers.as_deref()
        && plain_ranks.is_none()
    {
        let filter = RestrictedFilter {
            obligation,
            ja: ja.as_ref(),
            rules,
            carriers,
        };
        filter.apply(
            &horn,
            &mut reach,
            &origins,
            &seeds,
            &mut dependency,
            probe,
            memory,
            meter,
        )?;
    }
    if let Some((graph, cells)) = ja {
        graph.release(memory)?;
        memory.release_vec(cells)?;
    }
    if let Some(carriers) = carriers {
        memory.release_vec(carriers)?;
    }
    reach.release(memory)?;
    horn.edges.release(memory)?;
    memory.release_vec(horn.required)?;
    memory.release_vec(seeds)?;
    let requires_datalog_first = blocker.is_some() && plain_ranks.is_none();
    let ranks = if let Some(ranks) = plain_ranks {
        ranks
    } else if matches!(obligation, Obligation::Rank) {
        let graph = Adjacency::build(nodes, dependency, memory, meter)?;
        let components = graph.components(memory, meter)?;
        graph.release(memory)?;
        if let Some(origin) = cycle(&components, &rule_origins, &origins, meter)? {
            return Err(if requires_datalog_first {
                TerminationError::RestrictedJointUncertified { origin }
            } else {
                TerminationError::JointUncertified { origin }
            });
        }
        // Tarjan numbers from sink to source. In an acyclic dependency
        // graph, the existing component buffer already holds strict ranks.
        components
    } else {
        Vec::new()
    };
    let origin_count = origins.len();
    memory.release_vec(origins)?;
    memory.release_vec(rule_origins)?;
    meter.charge(0)?;
    Ok(JointRanks {
        ranks,
        origins: origin_count,
        rules,
        requires_datalog_first,
    })
}

fn cycle(
    components: &[usize],
    rule_origins: &[core::ops::Range<usize>],
    origins: &[Origin],
    meter: &mut Meter<'_>,
) -> Result<Option<SourcePosition>, TerminationError> {
    for (rule, owned) in rule_origins.iter().enumerate() {
        for origin in owned.clone() {
            meter.charge(1)?;
            if components[rule] == components[rule_origins.len() + origin] {
                return origins[origin]
                    .position
                    .map(Some)
                    .ok_or(TerminationError::OriginWithoutPosition { origin });
            }
        }
    }
    Ok(None)
}

fn prove_edge<A: Admission + ?Sized>(
    obligation: Obligation<'_>,
    dependency: &mut Vec<Edge>,
    (from, to): Edge,
    memory: &mut Memory<'_, A>,
) -> Result<(), TerminationError> {
    match obligation {
        Obligation::Rank => Ok(memory.push(dependency, (from, to))?),
        Obligation::Check(ranks) if ranks[from] > ranks[to] => Ok(()),
        Obligation::Check(ranks) => Err(TerminationError::RankViolation {
            from,
            to,
            from_rank: ranks[from],
            to_rank: ranks[to],
        }),
    }
}

struct RestrictedFilter<'a> {
    obligation: Obligation<'a>,
    ja: Option<&'a (Adjacency, Vec<usize>)>,
    rules: usize,
    carriers: &'a [Carrier],
}

impl RestrictedFilter<'_> {
    fn needs_probe(&self, from: usize, to: usize) -> bool {
        match self.obligation {
            Obligation::Rank => self.ja.is_some_and(|(_, scc)| scc[from] == scc[to]),
            Obligation::Check(rank) => rank[from] <= rank[to],
        }
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "the filter borrows the shared Horn network and its admitted buffers, without copying or owning them"
    )]
    fn apply<A: Admission + ?Sized>(
        &self,
        horn: &Horn,
        reach: &mut Reach,
        origins: &[Origin],
        seeds: &[usize],
        edges: &mut Vec<Edge>,
        probe: &mut Blocker<'_, A>,
        memory: &mut Memory<'_, A>,
        meter: &mut Meter<'_>,
    ) -> Result<(), TerminationError> {
        // A per-rule generation mark records a surviving carrier. Subsequent
        // carriers of that edge cannot change the answer and need no query.
        let mut live = Vec::new();
        memory.reserve(&mut live, self.rules)?;
        meter.charge(self.rules)?;
        live.resize(self.rules, usize::MAX);
        let words = CarrierWord::build(self.carriers, memory, meter)?;
        for (index, origin) in origins.iter().enumerate() {
            meter.charge(1)?;
            let from = self.rules + index;
            if let Some((graph, _)) = self.ja {
                let mut cyclic = false;
                for &to in graph.row(from) {
                    meter.charge(1)?;
                    if self.needs_probe(from, to) {
                        cyclic = true;
                    } else {
                        memory.push(edges, (from, to))?;
                    }
                }
                if !cyclic {
                    continue;
                }
            }
            let reached = reach.propagate(horn, &seeds[origin.seeds.clone()], memory, meter)?;
            for &node in reached {
                meter.charge(1)?;
                if node < self.rules {
                    continue;
                }
                if let Some(carrier) = CarrierWord::index(&words, node).map(|at| &self.carriers[at])
                    && self.needs_probe(from, carrier.rule)
                    && live[carrier.rule] != index
                {
                    let source = origin
                        .position
                        .ok_or(TerminationError::OriginWithoutPosition { origin: index })?;
                    if !probe(source, carrier.source, memory, meter)? {
                        live[carrier.rule] = index;
                    }
                }
            }
            for &node in reached {
                meter.charge(1)?;
                if node < self.rules && self.needs_probe(from, node) && live[node] == index {
                    prove_edge(self.obligation, edges, (from, node), memory)?;
                }
            }
        }
        memory.release_vec(words)?;
        memory.release_vec(live)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clause::ClauseTerm;
    use purrdf_lex::allocation::Resident;
    use purrdf_testkit::rng::SplitMix64;

    /// Repeated global closure over explicit write/read pairs is independent
    /// of both the mask hubs and the worklist's demand counters.
    #[test]
    fn factored_four_slot_null_flow_matches_dense_horn_closure() {
        const POSITIONS: usize = 32;
        let mut rng = SplitMix64::new(0x2f9b_1ad8_c373_d01a);
        for _ in 0..32 {
            let mut resident = Resident;
            let mut memory = Memory::new(&mut resident);
            let mut meter = Meter {
                work: 0,
                limits: super::super::AnalysisLimits::default(),
                stop: None,
            };
            let mut network = Network::<4>::new();
            let mut required = Vec::new();
            for ordinal in 0..POSITIONS {
                let write = ordinal < POSITIONS / 2;
                let slot = rng.below_usize(4);
                let key = core::array::from_fn(|i| {
                    let value = rng.below_usize(5);
                    if i == slot || (value == FRESH && !write) {
                        ANY
                    } else {
                        value
                    }
                });
                let mask = key.iter().enumerate().fold(0, |mask, (slot, &value)| {
                    mask | (u16::from(value != ANY) << slot)
                });
                let node = network.node(1, &mut memory).unwrap();
                required.push(1);
                memory
                    .push(
                        &mut network.positions,
                        Position {
                            slot,
                            key,
                            mask,
                            node,
                            write,
                        },
                    )
                    .unwrap();
            }
            let mut dense = Vec::new();
            for write in network.positions.iter().filter(|p| p.write) {
                for read in network.positions.iter().filter(|p| !p.write) {
                    if write.slot == read.slot
                        && write
                            .key
                            .iter()
                            .zip(read.key)
                            .all(|(&a, b)| a == ANY || b == ANY || a == b)
                    {
                        dense.push((write.node, read.node));
                    }
                }
            }
            required.resize(required.len() + 12, 2);
            for _ in 0..12 {
                let left = POSITIONS / 2 + rng.below_usize(POSITIONS / 2);
                let right = POSITIONS / 2 + (left + 1) % (POSITIONS / 2);
                let sink = rng.below_usize(POSITIONS / 2);
                let gate = network.node(2, &mut memory).unwrap();
                let arcs = [(left, gate), (right, gate), (gate, sink)];
                dense.extend(arcs);
                for arc in arcs {
                    memory.push(&mut network.arcs, arc).unwrap();
                }
            }
            network.route(&mut memory, &mut meter).unwrap();
            let Network {
                required: counts,
                arcs,
                ..
            } = network;
            let edges = Adjacency::build(counts.len(), arcs, &mut memory, &mut meter).unwrap();
            let bound = counts.len() + edges.targets.len() + 2;
            let horn = Horn {
                edges,
                required: counts,
            };
            let mut reach = Reach::new(horn.required.len(), &mut memory, &mut meter).unwrap();
            for origin in 0..(POSITIONS / 2) {
                let seeds = [origin, (origin + 1) % (POSITIONS / 2)];
                let mut expected = vec![false; required.len()];
                for position in seeds {
                    expected[position] = true;
                }
                loop {
                    let mut next = expected.clone();
                    for (node, item) in next.iter_mut().enumerate() {
                        *item |= dense
                            .iter()
                            .filter(|&&(from, to)| to == node && expected[from])
                            .count()
                            >= required[node];
                    }
                    if expected == next {
                        break;
                    }
                    expected = next;
                }
                let before = meter.work;
                let mut observed = vec![false; expected.len()];
                for &node in reach
                    .propagate(&horn, &seeds, &mut memory, &mut meter)
                    .unwrap()
                {
                    if let Some(item) = observed.get_mut(node) {
                        *item = true;
                    }
                }
                assert_eq!(observed, expected);
                assert!(
                    meter.work - before <= bound as u64,
                    "one origin visits every reached arc at most once"
                );
            }
        }
    }

    /// Rank evidence is checked against the nodes of the program it claims to
    /// rank: a short vector and a non-decreasing edge each refuse with the
    /// operands that were compared, and the rank the analysis produced passes.
    #[test]
    fn rank_evidence_refusals_name_the_count_and_the_edge() {
        use crate::clause::HeadDisjunct;
        const KIND: &str = "https://example.org/kind";
        const LINK: &str = "https://example.org/link";
        let program = [
            DlClause::new(
                vec![HeadDisjunct::new(vec![ClauseAtom::positive(
                    ClauseTerm::var("x"),
                    LINK,
                    ClauseTerm::var("y"),
                )])],
                vec!["y".into()],
                vec![ClauseAtom::positive(
                    ClauseTerm::var("x"),
                    KIND,
                    ClauseTerm::iri("https://example.org/A"),
                )],
            ),
            DlClause::datalog(
                ClauseAtom::positive(
                    ClauseTerm::var("x"),
                    KIND,
                    ClauseTerm::iri("https://example.org/B"),
                ),
                vec![ClauseAtom::positive(
                    ClauseTerm::var("x"),
                    LINK,
                    ClauseTerm::var("y"),
                )],
            ),
        ];
        let run = |obligation: Obligation<'_>| {
            let mut resident = Resident;
            let mut memory = Memory::new(&mut resident);
            let mut meter = Meter {
                work: 0,
                limits: super::super::AnalysisLimits::default(),
                stop: None,
            };
            verify_or_rank(&program, obligation, &mut memory, &mut meter)
        };
        let produced = run(Obligation::Rank).unwrap();
        let nodes = produced.ranks.len();
        assert!(run(Obligation::Check(&produced.ranks)).is_ok());
        assert_eq!(
            run(Obligation::Check(&produced.ranks[..nodes - 1])).err(),
            Some(TerminationError::RankCountMismatch {
                expected: nodes,
                found: nodes - 1
            })
        );
        assert_eq!(
            run(Obligation::Check(&vec![0; nodes])).err(),
            Some(TerminationError::RankViolation {
                from: 0,
                to: produced.rules,
                from_rank: 0,
                to_rank: 0,
            })
        );
    }
}
