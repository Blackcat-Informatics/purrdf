// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Reachable writers over the same factored compatibility relation as JA.

use super::{ANY, Adjacency, Constant, FRESH, Horn, Network, Position, Reach, constants, locate};
use crate::chase::termination::{Meter, TerminationError};
use crate::clause::{ClauseAtom, DlClause};
use crate::cursor::visit_source_rows;
use crate::id::{PartitionId, TermId};
use crate::store::{Arity, Bound, PartitionRef, RelationStore, StoreShape, TermInterner};
use purrdf_core::FastMap;
use purrdf_core::hash::reserve_map_with_retained_memory;
use purrdf_lex::allocation::{Admission, Memory, StorageError};

#[derive(Default)]
struct ObjectDemand {
    cold_cells: u64,
    cold_visits: u64,
    orders: Vec<Vec<usize>>,
}

/// Temporary object orders shared by the proof's selectors, not memoized in the
/// resident seed. Keep the common one-partition demand counter inline.
#[derive(Default)]
pub(in crate::chase::termination) struct SeedObjectOrders {
    first: Option<(PartitionId, ObjectDemand)>,
    rest: FastMap<PartitionId, ObjectDemand>,
    map_bytes: usize,
    order_bytes: usize,
}

impl SeedObjectOrders {
    fn for_partition<const N: usize, A: Admission + ?Sized>(
        &mut self,
        partition: PartitionRef<'_, TermId, N>,
        memory: &mut Memory<'_, A>,
        meter: &mut Meter<'_>,
    ) -> Result<Option<&mut ObjectDemand>, TerminationError>
    where
        Arity<N>: StoreShape<N>,
    {
        let batches = partition.arrangement().batches();
        if batches.is_empty() {
            return Ok(None);
        }
        let count_cold = |meter: &mut Meter<'_>| {
            let mut cells = 0u64;
            for batch in batches {
                meter.charge(1)?;
                cells = cells.saturating_add(batch.cold_object_len() as u64);
            }
            Ok::<_, TerminationError>(cells)
        };
        meter.charge(1)?;
        let id = partition.id();
        let pending = if self.first.as_ref().is_some_and(|(first, _)| *first == id)
            || self.rest.contains_key(&id)
        {
            None
        } else {
            let cold_cells = count_cold(meter)?;
            if cold_cells == 0 {
                return Ok(None);
            }
            Some(ObjectDemand {
                cold_cells,
                ..ObjectDemand::default()
            })
        };
        let mut pending = pending;
        let (first, demand) = self
            .first
            .get_or_insert_with(|| (id, pending.take().expect("the first cold partition is new")));
        let demand = if *first == id {
            demand
        } else {
            if !self.rest.contains_key(&id) {
                let required = self
                    .rest
                    .len()
                    .checked_add(1)
                    .ok_or(StorageError::SizeOverflow)?;
                reserve_map_with_retained_memory(
                    &mut self.rest,
                    &mut self.map_bytes,
                    required,
                    memory,
                )?;
            }
            self.rest
                .entry(id)
                .or_insert_with(|| pending.expect("a missing partition is cold"))
        };
        if demand.cold_cells == 0 {
            return Ok(None);
        }
        // Wait until probes have examined the equivalent of two full cold scans.
        // Cheap first hits do not justify constructing the full order.
        if demand.orders.is_empty() && demand.cold_visits >= demand.cold_cells.saturating_mul(2) {
            // A shared join may have built a resident order since the first probe.
            demand.cold_cells = count_cold(meter)?;
            if demand.cold_cells == 0 {
                return Ok(None);
            }
            let before = memory.admitted_bytes();
            demand.orders = meter.native(memory, |memory| {
                memory.scope(|memory| {
                    let mut orders = Vec::new();
                    memory.reserve(&mut orders, batches.len())?;
                    for batch in batches {
                        memory.admission_mut().checkpoint(1)?;
                        orders.push(batch.source_object_order(memory)?);
                    }
                    Ok(orders)
                })
            })?;
            self.order_bytes += memory.admitted_bytes() - before;
        }
        Ok(Some(demand))
    }

    pub(in crate::chase::termination) const fn bytes(&self) -> usize {
        self.map_bytes + self.order_bytes
    }

    pub(in crate::chase::termination) fn release<A: Admission + ?Sized>(
        self,
        memory: &mut Memory<'_, A>,
    ) -> Result<(), StorageError> {
        let bytes = self.bytes();
        drop(self);
        memory.release_bytes(bytes)
    }
}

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
    orders: &mut SeedObjectOrders,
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
            if scan_seed(source, atom, memory, meter, orders, |_, _, _| Ok(true))? {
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

/// Visit exact native matches without allocating a binding per row. A true
/// visitor result finishes the scan; a refused visit never proves anything.
pub(in crate::chase::termination) fn scan_seed<const N: usize, A: Admission + ?Sized>(
    source: &RelationStore<TermInterner, N>,
    atom: &ClauseAtom<N>,
    memory: &mut Memory<'_, A>,
    meter: &mut Meter<'_>,
    orders: &mut SeedObjectOrders,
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
        let demand = if matches!(bound, Bound::Object(_)) {
            orders.for_partition(partition, memory, meter)?
        } else {
            None
        };
        let mut cold_visits = 0;
        let matched =
            visit_source_rows(
                partition.arrangement(),
                bound,
                demand
                    .as_ref()
                    .map_or(&[], |demand| demand.orders.as_slice()),
                meter,
                &mut cold_visits,
                |(subject, object, _), meter| {
                    let row = partition.row(subject, object);
                    if same.iter().enumerate().all(|(slot, earlier)| {
                        earlier.is_none_or(|earlier| row[slot] == row[earlier])
                    }) {
                        visit(row, memory, meter)
                    } else {
                        Ok(false)
                    }
                },
            )?;
        if let Some(demand) = demand {
            demand.cold_visits = demand.cold_visits.saturating_add(cold_visits);
        }
        if matched {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chase::termination::AnalysisLimits;
    use crate::clause::ClauseTerm;
    use purrdf_lex::allocation::Ceiling;

    #[test]
    fn admission_probes_a_cold_object_without_materializing_an_index() {
        const PREDICATE: &str = "https://example.org/p";
        const TARGET: &str = "https://example.org/target";
        const ABSENT: &str = "https://example.org/absent";
        const OTHER: &str = "https://example.org/other";
        const EMPTY: [[TermId; 4]; 0] = [];
        let mut seed = RelationStore::<TermInterner>::new();
        for i in 0..130 {
            let object = if matches!(i, 63 | 127 | 129) {
                "<https://example.org/target>"
            } else {
                "<https://example.org/other>"
            };
            seed.insert(
                &format!("<https://example.org/s/{i}>"),
                "<https://example.org/p>",
                object,
                RelationStore::DEFAULT_GRAPH,
            )
            .unwrap();
        }
        // The absent object is known to the dictionary, but not to this partition.
        seed.insert(
            "<https://example.org/warmup>",
            "<https://example.org/unrelated>",
            "<https://example.org/absent>",
            RelationStore::DEFAULT_GRAPH,
        )
        .unwrap();
        let partition = seed
            .partition(
                seed.term_id("<https://example.org/p>").unwrap(),
                seed.term_id(RelationStore::DEFAULT_GRAPH).unwrap(),
            )
            .unwrap();
        let bound = Bound::Object(seed.term_id("<https://example.org/target>").unwrap());
        let run =
            |object, work, memory: &mut Memory<'_, Ceiling>, orders: &mut SeedObjectOrders| {
                let mut matches = Vec::new();
                let atom =
                    ClauseAtom::positive(ClauseTerm::var("s"), PREDICATE, ClauseTerm::iri(object));
                let mut meter = Meter {
                    work: 0,
                    limits: AnalysisLimits { work },
                    stop: None,
                };
                let result = scan_seed(&seed, &atom, memory, &mut meter, orders, |row, _, _| {
                    matches.push(row);
                    Ok(false)
                });
                (result, meter.work, matches)
            };
        let mut ceiling = Ceiling(usize::MAX);
        let mut memory = Memory::new(&mut ceiling);
        let mut orders = SeedObjectOrders::default();
        let (result, cold_work, cold) = run(TARGET, u64::MAX, &mut memory, &mut orders);
        assert!(!result.unwrap());
        assert_eq!(cold.len(), 3);
        assert_eq!(partition.indexed_count(bound), None);
        let (result, _, prefix) = run(
            TARGET,
            cold_work - 1,
            &mut memory,
            &mut SeedObjectOrders::default(),
        );
        assert!(matches!(
            result,
            Err(TerminationError::WorkExhausted { .. })
        ));
        assert_eq!(prefix, cold[..2]);
        let (result, absent_work, absent) = run(ABSENT, u64::MAX, &mut memory, &mut orders);
        assert!(!result.unwrap());
        assert_eq!(absent, EMPTY);
        assert!(absent_work >= 130, "nonmatching positions must be metered");
        assert_eq!(partition.indexed_count(bound), None);
        memory.admission_mut().0 = 256;
        let (result, _, prefix) = run(TARGET, u64::MAX, &mut memory, &mut orders);
        assert!(matches!(
            result,
            Err(TerminationError::Storage(StorageError::AdmissionFailed))
        ));
        assert_eq!(prefix, EMPTY);
        assert_eq!(memory.admitted_bytes(), 0);
        assert_eq!(partition.indexed_count(bound), None);
        memory.admission_mut().0 = usize::MAX;
        let (result, _, indexed) = run(TARGET, u64::MAX, &mut memory, &mut orders);
        assert!(!result.unwrap());
        assert_eq!(indexed, cold);
        assert!(orders.bytes() > 0);
        assert_eq!(memory.admitted_bytes(), orders.bytes());
        assert_eq!(partition.indexed_count(bound), None);
        orders.release(&mut memory).unwrap();
        assert_eq!(memory.admitted_bytes(), 0);
        let mut late = SeedObjectOrders::default();
        for _ in 0..2 {
            let (result, _, matching) = run(TARGET, u64::MAX, &mut memory, &mut late);
            assert!(!result.unwrap());
            assert_eq!(matching, cold);
        }
        // Warm every original batch to compare the indexed and cold streams.
        let mut rows = partition.select(bound);
        while crate::cursor::LendingIterator::next(&mut rows).is_some() {}
        let mut orders = SeedObjectOrders::default();
        memory.admission_mut().0 = 256;
        let (result, warm_work, matching) = run(TARGET, u64::MAX, &mut memory, &mut late);
        assert!(!result.unwrap());
        assert_eq!(matching, cold);
        assert!(warm_work < cold_work);
        assert_eq!(late.bytes(), 0);
        for _ in 0..4 {
            let (result, _, warm) = run(OTHER, u64::MAX, &mut memory, &mut orders);
            assert!(!result.unwrap());
            assert_eq!(warm.len(), 127);
        }
        assert_eq!(orders.bytes(), 0);
        assert_eq!(memory.admitted_bytes(), 0);
    }
}
