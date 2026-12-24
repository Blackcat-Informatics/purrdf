// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Input facts a store asserts without holding their rows.
//!
//! A program that never reads some of its input facts needs three things of them: that
//! a derived fact equal to one is no new fact, that a computed term equal to one of
//! their terms is no generated term, and that they count in what the evaluation reports
//! and is limited by. The owner of the facts answers the first two by lexical surface;
//! the store keeps the counts.

use std::sync::Arc;

use super::{
    Arity, DictionaryTerm, RelationStore, StorageError, StoreShape, TermDictionary, fmt,
    try_map_row,
};

/// The owner of facts a store asserts without holding their rows.
///
/// Both answers are fixed for the lifetime of the store, and may also cover facts and
/// terms the store does hold.
pub trait WithheldFacts<const N: usize = 4>: fmt::Debug + Send + Sync {
    /// Whether the fact with exactly these surfaces is asserted.
    fn contains_row(&self, terms: [&str; N]) -> bool;
    /// Whether an asserted fact carries the term with exactly this surface.
    fn contains_term(&self, surface: &str) -> bool;
}

/// The withheld facts of one store with what they still add to its counts.
#[derive(Debug)]
pub(super) struct Withheld<const N: usize> {
    facts: Arc<dyn WithheldFacts<N>>,
    rows: usize,
    /// The terms of the facts the store's own dictionary does not hold.
    terms: u64,
    /// The surface bytes of `terms`.
    term_bytes: usize,
}

impl<const N: usize> Clone for Withheld<N> {
    fn clone(&self) -> Self {
        Self {
            facts: Arc::clone(&self.facts),
            ..*self
        }
    }
}

impl<const N: usize> Withheld<N> {
    pub(super) const fn term_bytes(&self) -> usize {
        self.term_bytes
    }
}

/// Withheld terms one insertion moves into the store's own dictionary.
#[derive(Clone, Copy, Default)]
pub(super) struct Admitted {
    terms: u64,
    bytes: usize,
}

impl<D: TermDictionary, const N: usize> RelationStore<D, N>
where
    Arity<N>: StoreShape<N>,
{
    /// Assert `facts` without holding their rows.
    ///
    /// `rows` counts the facts the store does not hold, `terms` and `term_bytes` the
    /// distinct terms of theirs its dictionary does not hold and their surface bytes.
    /// An evaluation counts them with the store's own, treats a derivation of one as a
    /// derivation of a stored fact, and never enumerates them: a program that can read
    /// one needs its row inserted instead. Insert every held input fact first; an
    /// insertion of a withheld fact afterwards is an insertion of a duplicate. Rows are
    /// enumerated by term number, so a program that observes the order needs the terms
    /// interned in the order a store of all the facts would intern them. A rule that last
    /// ran on a store without a row takes every row for new, so join steps equal those of
    /// a store of all the facts only where this one starts with a row too.
    #[must_use]
    pub fn with_withheld(
        mut self,
        facts: Arc<dyn WithheldFacts<N>>,
        rows: usize,
        terms: u64,
        term_bytes: usize,
    ) -> Self {
        self.withheld = Some(Withheld {
            facts,
            rows,
            terms,
            term_bytes,
        });
        self
    }

    /// The number of facts asserted without a row.
    pub(crate) fn withheld_rows(&self) -> usize {
        self.withheld.as_ref().map_or(0, |withheld| withheld.rows)
    }

    /// The distinct terms of the store and of its withheld facts.
    pub(crate) fn known_terms(&self) -> u64 {
        self.interner
            .term_count()
            .saturating_add(self.withheld.as_ref().map_or(0, |withheld| withheld.terms))
    }

    /// Whether a withheld fact carries this surface.
    pub(crate) fn withholds_term(&self, surface: &str) -> bool {
        self.withheld
            .as_ref()
            .is_some_and(|withheld| withheld.facts.contains_term(surface))
    }

    /// Whether this row is a withheld fact.
    pub(crate) fn withholds_row(
        &self,
        terms: [DictionaryTerm<'_, D::Id>; N],
    ) -> Result<bool, D::Error> {
        let Some(withheld) = &self.withheld else {
            return Ok(false);
        };
        let terms = try_map_row(terms, |term| term.lexical(&self.interner))?;
        Ok(withheld
            .facts
            .contains_row(terms.each_ref().map(AsRef::as_ref)))
    }

    /// The withheld terms among the row positions the dictionary does not know.
    pub(super) fn withheld_admission(
        &self,
        known: &[Option<D::Id>; N],
        terms: &[DictionaryTerm<'_, D::Id>; N],
    ) -> Result<Admitted, StorageError> {
        let mut admitted = Admitted::default();
        if self.withheld.is_none() {
            return Ok(admitted);
        }
        for (position, term) in terms.iter().enumerate() {
            let DictionaryTerm::Surface(surface) = *term else {
                continue;
            };
            let repeated = terms[..position].iter().any(
                |earlier| matches!(earlier, DictionaryTerm::Surface(other) if *other == surface),
            );
            if known[position].is_none() && !repeated && self.withholds_term(surface) {
                admitted.terms += 1;
                admitted.bytes = admitted
                    .bytes
                    .checked_add(surface.len())
                    .ok_or(StorageError::SizeOverflow)?;
            }
        }
        Ok(admitted)
    }

    /// Count terms the dictionary now holds with the store's own only.
    pub(super) fn admit_withheld(&mut self, admitted: Admitted) {
        if let Some(withheld) = &mut self.withheld {
            withheld.terms = withheld.terms.saturating_sub(admitted.terms);
            withheld.term_bytes = withheld.term_bytes.saturating_sub(admitted.bytes);
        }
    }
}
