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
    Arity, DictionaryError, DictionaryTerm, RelationStore, StorageError, StoreShape,
    TermDictionary, fmt, try_map_row,
};

/// The owner of facts a store asserts without holding their rows.
///
/// Both answers are fixed for the lifetime of the store, and may also cover facts and
/// terms the store does hold. A fact the owner covers must not be retracted from the
/// store: a term reclaimed after such a retraction is counted as still withheld.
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

    /// The withheld terms among `terms` the dictionary does not know, looked up here.
    pub(super) fn withheld_lookup(
        &self,
        terms: &[DictionaryTerm<'_, D::Id>; N],
    ) -> Result<Admitted, DictionaryError<D::Error>> {
        if self.withheld.is_none() {
            return Ok(Admitted::default());
        }
        let known = try_map_row(*terms, |term| match term {
            DictionaryTerm::Id(id) => Ok(Some(id)),
            DictionaryTerm::Surface(surface) => self.interner.lookup_term(surface),
        })
        .map_err(DictionaryError::Source)?;
        Ok(self.withheld_admission(&known, terms)?)
    }

    /// Release `id` from the dictionary through `release`. A withheld fact that carries
    /// the term still asserts it, so its count and bytes return to the withheld ones.
    pub(crate) fn release_term(
        &mut self,
        id: D::Id,
        release: impl FnOnce(&mut D, D::Id) -> Result<(), DictionaryError<D::Error>>,
    ) -> Result<(), DictionaryError<D::Error>> {
        let returned = if self.withheld.is_some() {
            let surface = self
                .interner
                .resolve_term(id)
                .map_err(DictionaryError::Source)?;
            let surface = surface.as_ref();
            self.withholds_term(surface).then_some(surface.len())
        } else {
            None
        };
        release(&mut self.interner, id)?;
        if let (Some(withheld), Some(bytes)) = (&mut self.withheld, returned) {
            withheld.terms = withheld.terms.saturating_add(1);
            withheld.term_bytes = withheld.term_bytes.saturating_add(bytes);
        }
        Ok(())
    }

    /// Count terms the dictionary now holds with the store's own only.
    pub(super) fn admit_withheld(&mut self, admitted: Admitted) {
        if let Some(withheld) = &mut self.withheld {
            withheld.terms = withheld.terms.saturating_sub(admitted.terms);
            withheld.term_bytes = withheld.term_bytes.saturating_sub(admitted.bytes);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chase::{ChaseError, chase_with};
    use crate::clause::{ClauseAtom, ClauseTerm, DlClause};
    use crate::dictionary::ReclaimDictionary;
    use crate::guard::NoGuards;
    use crate::seminaive::{
        BudgetReport, BudgetResource, EvalOptions, Maintained, ResumeProgress, SessionContext,
        compile,
    };
    use crate::store::{ReclaimingInterner, TermInterner};
    use purrdf_hash::hex::Digest32;
    use purrdf_lex::allocation::Resident;

    const HELD: [&str; 3] = ["a", "edge", "b"];
    const UNREAD: [&str; 3] = ["a", "unread", "withheld"];

    /// The one fact [`UNREAD`].
    #[derive(Debug)]
    struct Unread;

    impl WithheldFacts<3> for Unread {
        fn contains_row(&self, terms: [&str; 3]) -> bool {
            terms == UNREAD
        }

        fn contains_term(&self, surface: &str) -> bool {
            UNREAD.contains(&surface)
        }
    }

    /// Both facts over `dictionary`: with a row each, or with [`UNREAD`] withheld.
    fn facts<D: TermDictionary + Default>(dictionary: D, held: bool) -> RelationStore<D, 3>
    where
        D::Error: fmt::Debug,
    {
        let mut store = RelationStore::with_dictionary(dictionary);
        store
            .insert_terms(HELD.map(DictionaryTerm::Surface))
            .unwrap();
        if held {
            store
                .insert_terms(UNREAD.map(DictionaryTerm::Surface))
                .unwrap();
            return store;
        }
        let unknown = ["unread", "withheld"]
            .into_iter()
            .filter(|term| store.interner.lookup_term(term).unwrap().is_none());
        let (terms, bytes) = unknown.fold((0, 0), |(terms, bytes), term| {
            (terms + 1, bytes + term.len())
        });
        store.with_withheld(Arc::new(Unread), 1, terms, bytes)
    }

    fn atom(subject: ClauseTerm, predicate: &str, object: ClauseTerm) -> ClauseAtom<3> {
        ClauseAtom::triple(subject, ClauseTerm::literal(predicate), object)
    }

    /// `?x path <object>` for every `?x edge ?y`.
    fn program(object: ClauseTerm) -> Vec<DlClause<3>> {
        vec![DlClause::datalog(
            atom(ClauseTerm::var("x"), "path", object),
            vec![atom(ClauseTerm::var("x"), "edge", ClauseTerm::var("y"))],
        )]
    }

    /// The budget of a saturated maintained model of `store`, after `admitted`.
    fn maintained<D: ReclaimDictionary>(
        store: RelationStore<D, 3>,
        admitted: Option<[&str; 3]>,
    ) -> BudgetReport {
        let program = compile(program(ClauseTerm::var("y"))).unwrap();
        let options = EvalOptions::default();
        let context = SessionContext {
            snapshot: Digest32::new([1; 32]),
            guards: Digest32::new([2; 32]),
            evidence: Digest32::new([3; 32]),
        };
        let mut model = Maintained::<u64, Resident, _, 3>::new_reclaiming(
            &program, store, &NoGuards, context, options,
        )
        .unwrap();
        assert!(matches!(
            model.resume(options, None),
            Ok(ResumeProgress::Complete)
        ));
        if let Some(terms) = admitted {
            model
                .admit_terms(terms.map(DictionaryTerm::Surface))
                .unwrap();
        }
        model.budget()
    }

    /// A chase under an arena limit that the input and what it derives fill exactly
    /// admits a derived row with a withheld term, whose bytes the input already counts,
    /// and refuses the row with a term neither the store nor its withheld facts know.
    #[test]
    fn a_chase_counts_the_bytes_of_a_withheld_term_once() {
        let derive = |object: &str, held: bool, limit: u64| {
            chase_with(
                &program(ClauseTerm::literal(object)),
                facts(TermInterner::default(), held),
                &EvalOptions::default().with_max_term_arena_bytes(limit),
                None,
            )
            .map(|outcome| outcome.budget())
        };
        let limit = u64::try_from("aedgebunreadwithheldpath".len()).unwrap();
        assert_eq!(
            derive("withheld", false, limit).unwrap(),
            derive("withheld", true, limit).unwrap()
        );
        assert!(matches!(
            derive("unknown!", false, limit),
            Err(ChaseError::BudgetExhausted {
                resource: BudgetResource::TermArenaBytes,
                ..
            })
        ));
    }

    /// A maintained model that takes a withheld term into its dictionary counts it as a
    /// model of all the facts does: as an input term, with its bytes once.
    #[test]
    fn an_admitted_withheld_term_is_no_generated_term() {
        let budget = |held| maintained(facts(ReclaimingInterner::default(), held), Some(UNREAD));
        assert_eq!(budget(false), budget(true));
    }

    /// Reclaiming a dictionary term that only a withheld fact uses keeps it in the
    /// counts; a term no fact uses leaves them.
    #[test]
    fn a_reclaimed_term_of_a_withheld_fact_stays_counted() {
        let budget = |held, numbered: &'static str| {
            let mut dictionary = ReclaimingInterner::default();
            dictionary
                .with_interned([DictionaryTerm::Surface(numbered)], |_, _| Ok(()))
                .unwrap();
            maintained(facts(dictionary, held), None)
        };
        assert_eq!(budget(false, "withheld"), budget(true, "withheld"));
        assert_eq!(budget(false, "stray"), budget(true, "stray"));
    }

    /// A refused dictionary transaction moves no withheld term out of the counts.
    #[test]
    fn a_refused_admission_keeps_the_withheld_counts() {
        let mut store = facts(TermInterner::default(), false);
        let counts = (store.known_terms(), store.term_bytes());
        let terms = UNREAD.map(DictionaryTerm::Surface);
        let refused = store.intern_terms_checked(terms, |_, _| {
            Err::<(), _>(DictionaryError::Storage(StorageError::AllocationFailed))
        });
        assert!(refused.is_err());
        assert_eq!((store.known_terms(), store.term_bytes()), counts);
        store.intern_terms(terms).unwrap();
        assert_eq!((store.known_terms(), store.term_bytes()), counts);
    }
}
