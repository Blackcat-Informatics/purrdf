// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Close the dictionary over source ids in postorder. Keep scalar bytes in
//! one arena so a paged view can release each guard before the next read.

use super::{CapacitySpace, PackLimits};
use super::{DictEntry, EncodeError, EncodedDict, RDF_REIFIES, encode_values};
use crate::ir::term::{StrRange, push_arena_str_with_memory};
use crate::ir::term_walk::{Nested, try_fold_nested_with_memory};
use crate::{DatasetView, FastMap, TermGuard, TermLookupError, TermRef, ViewTermId};
use purrdf_lex::allocation::{Memory, Resident, StorageError};

struct Closure<'a, Id> {
    memory: Memory<'a, Resident>,
    limits: PackLimits,
    pending: usize,
    arena: Vec<u8>,
    entries: Vec<DictEntry<u64>>,
    slots: FastMap<Id, u64>,
}

impl<Id: ViewTermId> Closure<'_, Id> {
    fn text(&mut self, s: &str) -> Result<StrRange<u64>, StorageError> {
        self.limits.check(
            CapacitySpace::PackText,
            self.arena.len() as u128 + s.len() as u128,
        )?;
        push_arena_str_with_memory(&mut self.arena, s, &mut self.memory)
    }

    fn add(&mut self, id: Id, entry: DictEntry<u64>) -> Result<u64, StorageError> {
        self.limits
            .check(CapacitySpace::PackTerms, self.entries.len() as u128 + 1)?;
        let slot = self.entries.len() as u64;
        self.slots
            .try_reserve(1)
            .map_err(|_| StorageError::AllocationFailed)?;
        self.memory.push(&mut self.entries, entry)?;
        self.slots.insert(id, slot);
        Ok(slot)
    }

    fn visit<D: DatasetView<Id = Id>>(
        &mut self,
        view: &D,
        id: Id,
    ) -> Result<(), EncodeError<D::ReadError>> {
        if self.slots.contains_key(&id) {
            return Ok(());
        }
        try_fold_nested_with_memory(
            id,
            self,
            |this, id, _| {
                if let Some(&slot) = this.slots.get(&id) {
                    return Ok(Nested::Leaf(slot));
                }
                let guard = view.resolve(id).map_err(TermLookupError::Read)?;
                let entry = match guard.term() {
                    TermRef::Triple { s, p, o } => {
                        this.pending += 1;
                        this.limits
                            .check(CapacitySpace::PackDepth, this.pending as u128)?;
                        return Ok(Nested::Triple(s, p, o));
                    }
                    TermRef::Iri(iri) => DictEntry::Iri(this.text(iri)?),
                    TermRef::Blank { label, scope } => DictEntry::Blank {
                        label: this.text(label)?,
                        scope,
                    },
                    TermRef::Literal {
                        lexical,
                        language,
                        direction,
                        datatype,
                    } => {
                        let lexical = this.text(lexical)?;
                        let language = language.map(|lang| this.text(lang)).transpose()?;
                        drop(guard);
                        let slot = if let Some(&slot) = this.slots.get(&datatype) {
                            if !matches!(this.entries[slot as usize], DictEntry::Iri(_)) {
                                return Err(EncodeError::Source(TermLookupError::ForeignId));
                            }
                            slot
                        } else {
                            let dt = view.resolve(datatype).map_err(TermLookupError::Read)?;
                            let TermRef::Iri(iri) = dt.term() else {
                                return Err(EncodeError::Source(TermLookupError::ForeignId));
                            };
                            let range = this.text(iri)?;
                            this.add(datatype, DictEntry::Iri(range))?
                        };
                        DictEntry::Literal {
                            lexical,
                            language,
                            direction,
                            datatype: slot,
                        }
                    }
                };
                Ok(Nested::Leaf(this.add(id, entry)?))
            },
            |this, id, s, p, o, _| {
                this.pending -= 1;
                Ok(this.add(id, DictEntry::Triple { s, p, o })?)
            },
            |_, _, _| {},
            |error, _| EncodeError::Storage(error),
            &mut Memory::new(&mut Resident),
        )?;
        Ok(())
    }

    fn encode(mut self) -> super::Encoding<Id> {
        let mut ranks = vec![0; self.entries.len()];
        let mut order: Vec<_> = (0..self.entries.len())
            .filter(|&i| !matches!(self.entries[i], DictEntry::Triple { .. }))
            .collect();
        let key = |i: usize| {
            self.entries[i].key(&self.arena, |dt| {
                // The closure admits only IRI datatypes.
                let DictEntry::Iri(range) = self.entries[dt as usize] else {
                    unreachable!()
                };
                range
            })
        };
        order.sort_unstable_by_key(|&i| key(i));
        let has_triples = order.len() < self.entries.len();
        let mut unique = 0;
        for i in 0..order.len() {
            let slot = order[i];
            if unique == 0 || key(order[unique - 1]) != key(slot) {
                order[unique] = slot;
                unique += 1;
            }
            ranks[slot] = unique as u64;
        }
        order.truncate(unique);
        if has_triples {
            rank_triples(&self.entries, &mut ranks, &mut order);
        }

        let values = order.iter().map(|&slot| {
            self.entries[slot]
                .resolve(&self.arena)
                .map_ids(|i| ranks[i as usize])
        });
        let dict = EncodedDict {
            n_terms: order.len() as u64,
            values_bytes: encode_values(values),
        };
        for slot in self.slots.values_mut() {
            *slot = ranks[*slot as usize];
        }
        (dict, self.slots)
    }
}

/// Hash-cons triples by child identity. Postorder makes all three child
/// identities available, including for two source ids with equal values.
/// Scalar identities are already final ranks. Triple identities are provisional.
fn rank_triples(entries: &[DictEntry<u64>], ranks: &mut [u64], order: &mut Vec<usize>) {
    let first = order.len() as u64 + 1;
    let mut children = Vec::new();
    let mut intern = FastMap::default();
    for (i, entry) in entries.iter().enumerate() {
        if let DictEntry::Triple { s, p, o } = *entry {
            let key = [s, p, o].map(|child| ranks[child as usize]);
            ranks[i] = *intern.entry(key).or_insert_with(|| {
                children.push(key);
                order.push(i);
                order.len() as u64
            });
        }
    }
    drop(intern);
    // A sorted sequence of child tuples certifies its own order by induction
    // on depth. This covers a chain in one pass, even with shared children.
    if children.is_sorted() {
        return;
    }
    let triples = &mut order[(first - 1) as usize..];
    let mut final_ids = vec![0; triples.len()];
    if children.iter().all(|&[s, p, _]| s < first && p < first) {
        sort_object_chains(triples, ranks, first, &mut children, &mut final_ids);
    } else {
        // A view can also supply nested subjects or predicates.
        // Only the first unequal child can decide. Its identities differ, so
        // there is no need to backtrack or expand equal subgraphs.
        triples.sort_unstable_by(|&a, &b| {
            let (mut x, mut y) = (ranks[a], ranks[b]);
            while x != y && x >= first && y >= first {
                let lhs = children[(x - first) as usize];
                let rhs = children[(y - first) as usize];
                for (l, r) in lhs.into_iter().zip(rhs) {
                    if l != r {
                        (x, y) = (l, r);
                        break;
                    }
                }
            }
            x.cmp(&y)
        });
    }
    for (i, &slot) in triples.iter().enumerate() {
        final_ids[(ranks[slot] - first) as usize] = first + i as u64;
    }
    for rank in ranks.iter_mut() {
        if *rank >= first {
            *rank = final_ids[(*rank - first) as usize];
        }
    }
}

/// RDF object chains are strings of (subject, predicate) pairs ending in
/// a scalar. Rank prefixes of length 1, 2, 4, ... until all are distinct.
/// A scalar tail precedes any triple. Equal complete strings were already
/// interned together, so a tied class always has a longer prefix to inspect.
fn sort_object_chains(
    triples: &mut [usize],
    ranks: &[u64],
    first: u64,
    keys: &mut [[u64; 3]],
    classes: &mut [u64],
) {
    let local = |slot: usize| (ranks[slot] - first) as usize;
    loop {
        let prefix = |slot: usize| {
            let [a, b, tail] = keys[local(slot)];
            (a, b, tail.min(first))
        };
        triples.sort_unstable_by_key(|&slot| prefix(slot));
        let mut count = 0;
        for group in triples.chunk_by(|&x, &y| prefix(x) == prefix(y)) {
            count += 1;
            for &slot in group {
                classes[local(slot)] = count;
            }
        }
        if count == triples.len() as u64 {
            return;
        }
        // Every tail precedes its parent in postorder. Reverse iteration
        // reads the previous round's tails without a second jump table.
        for i in (0..keys.len()).rev() {
            let tail = keys[i][2];
            keys[i] = if tail < first {
                [classes[i], 0, tail]
            } else {
                let next = (tail - first) as usize;
                [classes[i], classes[next], keys[next][2]]
            };
        }
    }
}

pub(super) fn collect<D: DatasetView>(
    view: &D,
    limits: PackLimits,
) -> Result<super::Encoding<D::Id>, EncodeError<D::ReadError>> {
    let mut admission = Resident;
    let mut terms = Closure {
        limits,
        pending: 0,
        memory: Memory::new(&mut admission),
        arena: Vec::new(),
        entries: Vec::new(),
        slots: FastMap::default(),
    };
    let mut count = 0u128;
    for q in view.quads().chain(view.annotation_quads()) {
        count += 1;
        limits.check(CapacitySpace::PackRows, count)?;
        for id in [q.s, q.p, q.o].into_iter().chain(q.g) {
            terms.visit(view, id)?;
        }
    }
    for q in view.reifier_quads() {
        count += 1;
        limits.check(CapacitySpace::PackRows, count)?;
        for id in [q.s, q.p, q.o].into_iter().chain(q.g) {
            terms.visit(view, id)?;
        }
        let predicate = terms.slots[&q.p] as usize;
        if !matches!(
            terms.entries[predicate].resolve(&terms.arena),
            TermRef::Iri(RDF_REIFIES)
        ) {
            return Err(EncodeError::Source(TermLookupError::ForeignId));
        }
    }
    for (index, g) in view.named_graphs().enumerate() {
        limits.check(CapacitySpace::PackGraphs, index as u128 + 1)?;
        terms.visit(view, g)?;
    }
    Ok(terms.encode())
}
