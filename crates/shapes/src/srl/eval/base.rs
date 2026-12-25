// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Loading only the base triples a rule body can read.
//!
//! The rule store receives the rows of the predicates [`Lowered::base_reads`] names. The
//! frozen base graph answers for every other row ([`WithheldFacts`]): a derived triple
//! equal to one is not inferred, a computed term equal to one of its terms is not
//! generated, and the rows, terms and term bytes count in the usage and against the
//! limits as if they were stored.
//!
//! The store enumerates rows by term number, and a full load numbers each term where the
//! base graph first mentions it. So the terms of the loaded rows, and the base terms the
//! rule set's constants and data blocks name, are numbered in that same order before
//! any row is inserted.
//!
//! The evaluation counts join steps by what is new to a rule since it last ran, and takes
//! everything for new to a rule that last ran on a store without a row. So where a body
//! reads the store and no base row has a predicate one reads, the store receives the first
//! base row: it starts without a row only where a full load would.
//!
//! [`Lowered::base_reads`]: crate::srl::lower::Lowered::base_reads

use std::sync::Arc;

use ::purrdf_rdf::{QuadIds, RdfDataset, TermId, TermRef};
use purrdf_core::hash::table::HashTable;
use purrdf_datalog::store::{Arity, StoreShape, TermInterner, WithheldFacts};
use purrdf_lex::allocation::StorageError;

use super::{Codec, FastMap, FastSet, LabelPrefixes, RuleShape, RuleStore, Term};
use crate::data::{GraphFilter, quads_for_pattern_ids};
use crate::error::ShapesError;
use crate::model::rdf;
use crate::term::{term_id_is_spelled, term_id_to_native, write_term_id};

/// A base graph loads in part when at least one row in this many stays out. A partial
/// load reads every row to index and count its terms, whatever it leaves out: with one
/// row in eight left out it takes less time than a full load, with one in sixteen it
/// takes about the same.
const LEFT_OUT_SHARE: usize = 8;

/// The base default-graph rows — the RDF 1.2 statement layer included, as
/// `r rdf:reifies <<( s p o )>>` and annotation rows — in the dataset's order.
pub(super) fn rows(base: &RdfDataset) -> impl Iterator<Item = QuadIds> + '_ {
    quads_for_pattern_ids(base, None, None, None, GraphFilter::DefaultGraph).chain(
        base.reifier_quads()
            .chain(base.annotation_quads())
            .filter(|quad| quad.g.is_none()),
    )
}

/// Whether the quad table holds this triple in the default graph.
fn has_quad(base: &RdfDataset, s: TermId, p: TermId, o: TermId) -> bool {
    quads_for_pattern_ids(base, Some(s), Some(p), Some(o), GraphFilter::DefaultGraph)
        .next()
        .is_some()
}

/// Whether the reifier table holds this triple in the default graph.
fn has_reifier(base: &RdfDataset, s: TermId, p: TermId, o: TermId) -> bool {
    base.reifier_quads_of(s)
        .any(|quad| quad.g.is_none() && quad.p == p && quad.o == o)
}

fn surface_hash(surface: &str) -> u64 {
    purrdf_hash::fixed::FixedHasher::hash_terminal(0, surface.as_bytes())
}

/// The base graph as the owner of the facts the store does not hold.
#[derive(Debug)]
struct BaseFacts {
    base: Arc<RdfDataset>,
    /// Every term of a base row, by the hash of its surface.
    terms: HashTable<TermId>,
}

impl BaseFacts {
    /// The base term with exactly this surface.
    fn term(&self, surface: &str) -> Option<TermId> {
        self.terms
            .find(surface_hash(surface), |&id| {
                term_id_is_spelled(&self.base, id, surface)
            })
            .copied()
    }
}

impl<const N: usize> WithheldFacts<N> for BaseFacts {
    fn contains_row(&self, terms: [&str; N]) -> bool {
        // Only the default graph, whose surface is empty, holds base triples.
        if terms[3..].iter().any(|graph| !graph.is_empty()) {
            return false;
        }
        let (Some(p), Some(s), Some(o)) = (
            self.term(terms[1]),
            self.term(terms[0]),
            self.term(terms[2]),
        ) else {
            return false;
        };
        has_quad(&self.base, s, p, o)
            || has_reifier(&self.base, s, p, o)
            || self
                .base
                .annotations_of_with_graph(s)
                .any(|(predicate, object, graph)| graph.is_none() && predicate == p && object == o)
    }

    fn contains_term(&self, surface: &str) -> bool {
        if surface.is_empty() {
            return N > 3 && !self.terms.is_empty();
        }
        self.term(surface).is_some()
    }
}

/// What a base term is to the load.
const SEEN: u8 = 1;
/// Numbered in the store.
const NEEDED: u8 = 1 << 1;
const NUMBERED: u8 = 1 << 2;

/// The part of a base graph the store receives.
#[derive(Debug)]
pub(super) struct Selection {
    /// The predicates whose rows it receives.
    loaded: FastSet<TermId>,
    /// The one row it receives where no base row has such a predicate and a body reads the
    /// store.
    first: Option<QuadIds>,
    /// Whether a body reads the store at all, and so can observe the order of its rows.
    /// The rows can all be derived or from a data block: `loaded` may be empty.
    ordered: bool,
}

impl Selection {
    /// Whether the store receives this row.
    fn holds(&self, row: &QuadIds) -> bool {
        self.loaded.contains(&row.p)
            || self
                .first
                .is_some_and(|first| (first.s, first.p, first.o) == (row.s, row.p, row.o))
    }
}

/// The rows of `base` the store receives when its bodies read the predicates `reads`, or
/// `None` when too few rows stay out for a partial load to pay.
pub(super) fn selection(
    base: &RdfDataset,
    reads: &FastSet<String>,
) -> Result<Option<Selection>, StorageError> {
    let mut loaded: FastSet<TermId> = FastSet::default();
    loaded
        .try_reserve(reads.len())
        .map_err(|_| StorageError::AllocationFailed)?;
    loaded.extend(
        reads
            .iter()
            .filter_map(|predicate| base.term_id_by_iri(predicate)),
    );
    let (mut total, mut left_out) = (0usize, 0usize);
    for row in rows(base) {
        total += 1;
        left_out += usize::from(!loaded.contains(&row.p));
    }
    let ordered = !reads.is_empty();
    let first = if ordered && left_out == total {
        rows(base).next()
    } else {
        None
    };
    left_out -= usize::from(first.is_some());
    Ok(
        (left_out > 0 && left_out >= total / LEFT_OUT_SHARE).then_some(Selection {
            loaded,
            first,
            ordered,
        }),
    )
}

/// Load the selected rows; the store answers for the others. Tells `labels` and
/// `base_reifies` what a full load would.
pub(super) fn load<const N: usize>(
    base: &Arc<RdfDataset>,
    selection: &Selection,
    data: &[[Term; 3]],
    codec: &Codec,
    labels: &mut LabelPrefixes,
    base_reifies: &mut FastMap<Term, bool>,
) -> Result<RuleStore<N>, ShapesError>
where
    Arity<N>: RuleShape<N>,
{
    let refused = |_| StorageError::AllocationFailed;
    let mut roles: Vec<u8> = Vec::new();
    roles
        .try_reserve_exact(base.term_count())
        .map_err(refused)?;
    roles.resize(base.term_count(), 0);
    let mut terms: HashTable<TermId> = HashTable::new();
    terms
        .try_reserve(base.term_count(), |_| unreachable!("an empty index"))
        .map_err(|_| StorageError::AllocationFailed)?;
    let reifies = base.term_id_by_iri(rdf::REIFIES);
    let mut surface = String::new();
    let (mut row_count, mut term_bytes) = (0usize, 0usize);

    // One statement can stand in more than one table: it is one row.
    let statements = base
        .reifier_quads()
        .filter(|row| row.g.is_none() && !has_quad(base, row.s, row.p, row.o))
        .chain(base.annotation_quads().filter(|row| {
            row.g.is_none()
                && !has_quad(base, row.s, row.p, row.o)
                && !has_reifier(base, row.s, row.p, row.o)
        }));
    for row in quads_for_pattern_ids(&**base, None, None, None, GraphFilter::DefaultGraph)
        .chain(statements)
    {
        row_count += 1;
        let held = selection.holds(&row);
        for id in [row.s, row.p, row.o] {
            let role = &mut roles[id.index()];
            if *role & SEEN == 0 {
                *role |= SEEN;
                surface.clear();
                write_term_id(base, id, &mut surface)?;
                term_bytes = term_bytes
                    .checked_add(surface.len())
                    .ok_or(StorageError::SizeOverflow)?;
                terms.insert_unique(surface_hash(&surface), id, |_| {
                    unreachable!("the index is reserved for every term of the dataset")
                });
                if matches!(
                    base.resolve(id),
                    TermRef::Blank { .. } | TermRef::Triple { .. }
                ) {
                    labels.see(&term_id_to_native(&**base, id));
                }
            }
            if held {
                *role |= NEEDED;
            }
        }
        if Some(row.p) == reifies {
            *base_reifies
                .entry(term_id_to_native(&**base, row.s))
                .or_insert(false) |= matches!(base.resolve(row.o), TermRef::Triple { .. });
        }
    }
    let facts = BaseFacts {
        base: Arc::clone(base),
        terms,
    };

    // Numbering a term also registers it with the codec, which decodes the terms of the
    // derived rows.
    let mut interner = TermInterner::default();
    if selection.ordered {
        for constant in codec.terms.borrow().keys() {
            if let Some(id) = facts.term(constant) {
                roles[id.index()] |= NEEDED;
            }
        }
        for term in data.iter().flatten() {
            if let Some(id) = facts.term(&term.try_spelling()?) {
                roles[id.index()] |= NEEDED;
            }
        }
        for row in rows(base) {
            for position in <Arity<N> as StoreShape<N>>::MINT_ORDER {
                let Some(&id) = [row.s, row.p, row.o].get(position) else {
                    interner.intern("")?;
                    continue;
                };
                let role = &mut roles[id.index()];
                if *role & (NEEDED | NUMBERED) == NEEDED {
                    *role |= NUMBERED;
                    interner.intern(&codec.surface(&term_id_to_native(&**base, id))?)?;
                }
            }
        }
    }
    let mut store = RuleStore::<N>::with_dictionary(interner);
    if !selection.loaded.is_empty() || selection.first.is_some() {
        let mut spelled = [String::new(), String::new(), String::new()];
        for row in rows(base).filter(|row| selection.holds(row)) {
            for (text, id) in spelled.iter_mut().zip([row.s, row.p, row.o]) {
                text.clear();
                write_term_id(base, id, text)?;
            }
            store.insert_row(Arity::<N>::surface_row(
                spelled.each_ref().map(String::as_str),
            ))?;
        }
    }
    let term_count = facts.terms.len() + usize::from(N > 3 && row_count > 0);
    let left_out = (
        row_count - store.row_count(),
        term_count - store.interner().len(),
        term_bytes - store.interner().byte_len(),
    );
    Ok(store.with_withheld(Arc::new(facts), left_out.0, left_out.1 as u64, left_out.2))
}
