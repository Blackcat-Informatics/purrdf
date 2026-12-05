// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Reachable writers over the same factored compatibility relation as JA.

use super::{ANY, Adjacency, Constant, FRESH, Horn, Network, Position, Reach, constants, locate};
use crate::chase::termination::{Meter, TerminationError};
use crate::clause::{ClauseAtom, DlClause};
use crate::cursor::LendingIterator;
use crate::id::TermId;
use crate::store::{Arity, Bound, RelationStore, StoreShape, TermInterner};
use purrdf_lex::allocation::{Admission, Memory, StorageError};

#[derive(Clone, Copy, Debug, Default)]
pub(in crate::chase::termination) struct RuleSupport {
    gate: usize,
    pub(in crate::chase::termination) reachable: bool,
    /// The offset into the authored body support flags.
    pub(in crate::chase::termination) first_atom: usize,
}

pub(in crate::chase::termination) struct WriterProof {
    pub(in crate::chase::termination) rules: Vec<RuleSupport>,
    pub(in crate::chase::termination) immutable: Vec<bool>,
}

/// Sound upper bound to every reachable writer, including producers whose
/// projected tuple is already in the source. The rule conjunction drops
/// inter-atom equality only when reasoning about possible future support.
/// Actual source support tests all pinned and repeated positions exactly.
pub(in crate::chase::termination) fn reachable_writers<const N: usize, A: Admission + ?Sized>(
    program: &[DlClause<N>],
    source: &RelationStore<TermInterner, N>,
    memory: &mut Memory<'_, A>,
    meter: &mut Meter<'_>,
) -> Result<WriterProof, TerminationError>
where
    Arity<N>: StoreShape<N>,
{
    let values = constants(program, memory, meter)?;
    let mut network = Network::<N>::new();
    let mut seeds = Vec::new();
    let mut rules = Vec::new();
    let mut readers = Vec::new();
    memory.reserve(&mut rules, program.len())?;
    for clause in program {
        meter.charge(1)?;
        let gate = network.node(clause.body().len(), memory)?;
        let first_atom = readers.len();
        if clause.body().is_empty() {
            memory.push(&mut seeds, gate)?;
        }
        for atom in clause.body() {
            meter.charge(1)?;
            let node = network.node(1, memory)?;
            if seed_support(source, atom, memory, meter)? {
                memory.push(&mut seeds, node)?;
            }
            memory.push(&mut network.arcs, (node, gate))?;
            memory.push(&mut readers, node)?;
            memory.push(
                &mut network.positions,
                pattern(clause, atom, node, false, &values, meter)?,
            )?;
        }
        for atom in clause.head_atoms() {
            meter.charge(1)?;
            let node = network.node(1, memory)?;
            memory.push(&mut network.arcs, (gate, node))?;
            memory.push(
                &mut network.positions,
                pattern(clause, atom, node, true, &values, meter)?,
            )?;
        }
        rules.push(RuleSupport {
            gate,
            reachable: false,
            first_atom,
        });
    }
    network.route(memory, meter)?;
    memory.release_vec(values)?;
    let Network {
        required,
        arcs,
        positions,
        ..
    } = network;
    let horn = Horn {
        edges: Adjacency::build(required.len(), arcs, memory, meter)?,
        required,
    };
    let mut reach = Reach::new(horn.required.len(), memory, meter)?;
    reach.propagate(&horn, &seeds, memory, meter)?;
    for rule in &mut rules {
        meter.charge(1)?;
        rule.reachable = reach.contains(rule.gate);
    }
    seeds.clear();
    for pattern in &positions {
        meter.charge(1)?;
        if pattern.write && reach.contains(pattern.node) {
            memory.push(&mut seeds, pattern.node)?;
        }
    }
    // No exact seed rows are in this second closure. A marked reader must
    // overlap a reachable writer, not merely have an existing source row.
    reach.propagate(&horn, &seeds, memory, meter)?;
    let mut immutable = Vec::new();
    memory.reserve(&mut immutable, readers.len())?;
    for &node in &readers {
        meter.charge(1)?;
        immutable.push(!reach.contains(node));
    }
    memory.release_vec(positions)?;
    memory.release_vec(readers)?;
    memory.release_vec(seeds)?;
    reach.release(memory)?;
    horn.edges.release(memory)?;
    memory.release_vec(horn.required)?;
    Ok(WriterProof { rules, immutable })
}

fn pattern<const N: usize>(
    clause: &DlClause<N>,
    atom: &ClauseAtom<N>,
    node: usize,
    write: bool,
    values: &[Constant<'_>],
    meter: &mut Meter<'_>,
) -> Result<Position<N>, TerminationError> {
    let mut key = [ANY; N];
    let mut mask = 0;
    for (slot, term) in atom.terms().iter().enumerate() {
        meter.charge(1)?;
        if let Some(value) = Constant::of(term) {
            let at = locate(values, |candidate| candidate.compare(&value, meter))?;
            key[slot] = at.checked_add(2).ok_or(StorageError::SizeOverflow)?;
        } else if write && let Some(name) = term.variable() {
            for existential in clause.existentials() {
                meter.charge(1)?;
                if existential == name {
                    key[slot] = FRESH;
                    break;
                }
            }
        }
        if key[slot] != ANY {
            mask |= 1 << slot;
        }
    }
    // Reuse the same mask router. Every whole-atom pattern shares a routing
    // lane, and unlike a JA slot, it masks all constrained coordinates.
    Ok(Position {
        slot: 0,
        key,
        mask,
        node,
        write,
    })
}

fn seed_support<const N: usize, A: Admission + ?Sized>(
    source: &RelationStore<TermInterner, N>,
    atom: &ClauseAtom<N>,
    memory: &mut Memory<'_, A>,
    meter: &mut Meter<'_>,
) -> Result<bool, TerminationError>
where
    Arity<N>: StoreShape<N>,
{
    scan_seed(source, atom, memory, meter, |_, _, _| Ok(true))
}

/// Visit exact native matches without allocating a binding per row. A true
/// visitor result finishes the scan; a refused visit never proves anything.
pub(in crate::chase::termination) fn scan_seed<const N: usize, A: Admission + ?Sized>(
    source: &RelationStore<TermInterner, N>,
    atom: &ClauseAtom<N>,
    memory: &mut Memory<'_, A>,
    meter: &mut Meter<'_>,
    mut visit: impl FnMut(
        [TermId; N],
        &mut Memory<'_, A>,
        &mut Meter<'_>,
    ) -> Result<bool, TerminationError>,
) -> Result<bool, TerminationError>
where
    Arity<N>: StoreShape<N>,
{
    let terms = atom.terms();
    let mut ids = [None; N];
    let mut same = [None; N];
    for (slot, term) in terms.iter().enumerate() {
        meter.charge(1)?;
        if let Some(variable) = term.variable() {
            same[slot] = terms[..slot]
                .iter()
                .position(|term| term.variable() == Some(variable));
        } else {
            let surface = term
                .surface_in(memory)?
                .ok_or(TerminationError::InvalidEvidence)?;
            meter.charge(surface.len())?;
            ids[slot] = source.term_id(&surface);
            memory.release_string(surface)?;
            if ids[slot].is_none() {
                return Ok(false);
            }
        }
    }
    let bound = match (ids[0], ids[2]) {
        (Some(s), Some(o)) => Bound::Both(s, o),
        (Some(s), None) => Bound::Subject(s),
        (None, Some(o)) => Bound::Object(o),
        (None, None) => Bound::Any,
    };
    meter.charge(1)?;
    let mut partitions = crate::store::PartitionPosition::new(source, ids);
    while let Some(partition) = partitions.next_with_charge(source, None, || meter.charge(1))? {
        let mut rows = partition.select(bound);
        while let Some((subject, object, _)) = rows.next() {
            meter.charge(1)?;
            let row = partition.row(subject, object);
            if same
                .iter()
                .enumerate()
                .all(|(slot, earlier)| earlier.is_none_or(|earlier| row[slot] == row[earlier]))
                && visit(row, memory, meter)?
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}
