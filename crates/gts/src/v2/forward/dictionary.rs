// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::collections::TryReserveError;

use crate::FastSet;
use crate::v2::rdf::dictionary::{ByReferenceTerms, DictionaryPrefix};
use crate::v2::{
    ByReferenceTerm, DecodedTerms, DefinitionFindings, FoldError, RdfFold, Row, RowDisposition,
    SegmentDictionary, Term, TermId, TermReservation, ValueName,
};

/// Readable form of a local term.
#[derive(Debug)]
#[non_exhaustive]
pub enum TermValue<'a> {
    /// A resolved term with access to its datatype and child handles.
    Resolved(ResolvedTerm<'a>),
    /// Term backed by a previously declared value.
    ByReference(&'a ByReferenceTerm),
}

/// A readable term in the segment-local arena.
#[derive(Clone, Copy)]
pub struct ResolvedTerm<'a> {
    /// Local arena handle.
    pub handle: TermId,
    /// The term represented by the handle.
    pub term: &'a Term<'a>,
    arena: &'a RdfFold,
    prefix: Option<&'a RdfFold>,
}

impl<'a> ResolvedTerm<'a> {
    /// Look up a datatype or child handle in the same arena.
    #[must_use]
    pub fn resolve(self, handle: TermId) -> Option<&'a Term<'a>> {
        self.arena.term_after(handle, self.prefix)
    }
}

impl core::fmt::Debug for ResolvedTerm<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ResolvedTerm")
            .field("handle", &self.handle)
            .field("term", &self.term)
            .finish_non_exhaustive()
    }
}

/// Declarations seen earlier in the file and pairs already reported missing.
#[derive(Debug, Default)]
pub(super) struct Values<'a> {
    prefix: Option<&'a Self>,
    declared: FastSet<ValueName>,
    reported_missing: FastSet<ValueName>,
}

impl Values<'_> {
    pub(super) fn suffix(&self) -> Values<'_> {
        Values {
            prefix: Some(self),
            ..Values::default()
        }
    }

    fn was_declared(&self, name: ValueName) -> bool {
        core::iter::successors(Some(self), |values| values.prefix)
            .any(|values| values.declared.contains(&name))
    }

    fn mark_missing(&mut self, name: ValueName) -> bool {
        if core::iter::successors(self.prefix, |values| values.prefix)
            .any(|values| values.reported_missing.contains(&name))
        {
            return false;
        }
        self.reported_missing.insert(name)
    }

    pub(super) fn declare(&mut self, name: ValueName) -> Result<(), TryReserveError> {
        if !self.was_declared(name) {
            self.declared.try_reserve(1)?;
            self.declared.insert(name);
        }
        Ok(())
    }
}

#[derive(Debug)]
pub(super) struct Dictionary<'a> {
    pub(super) prefix: Option<DictionaryPrefix<'a>>,
    terms: SegmentDictionary,
    pub(super) fold: RdfFold,
    pub(super) references: ByReferenceTerms,
}

impl Dictionary<'_> {
    pub(super) fn new(segment: u64) -> Self {
        Self {
            prefix: None,
            terms: SegmentDictionary::new(segment),
            fold: RdfFold::default(),
            references: ByReferenceTerms::default(),
        }
    }

    pub(super) fn suffix(&self) -> Dictionary<'_> {
        Dictionary {
            prefix: Some(DictionaryPrefix {
                dictionary: &self.terms,
                fold: &self.fold,
                references: &self.references,
            }),
            terms: self.terms.suffix(),
            fold: self.fold.suffix(),
            references: ByReferenceTerms::default(),
        }
    }

    pub(super) const fn terms(&self) -> &SegmentDictionary {
        &self.terms
    }

    pub(super) fn check_annotations(&mut self, rows: &[Row]) -> Result<(), FoldError> {
        self.terms
            .check_annotations_after(&self.fold, rows, self.terms.row_scope(), self.prefix)
    }

    pub(super) fn forget_term_order(&mut self) {
        self.terms.forget_term_order();
    }

    pub(super) fn mark_doubt(&mut self) {
        self.terms.mark_doubt();
    }

    pub(super) fn mark_broken_link(&mut self) {
        self.terms.mark_broken_link();
    }

    pub(super) fn term(&self, id: u64) -> Option<TermValue<'_>> {
        let scope = self.terms.row_scope();
        if let Some(term) = self
            .references
            .get(id, scope)
            .or_else(|| self.prefix?.references.get(id, scope))
        {
            return Some(TermValue::ByReference(term));
        }
        let handle = self.terms.readable_after(id, self.prefix)?;
        let prefix = self.prefix.map(|base| base.fold);
        Some(TermValue::Resolved(ResolvedTerm {
            handle,
            term: self.fold.term_after(handle, prefix)?,
            arena: &self.fold,
            prefix,
        }))
    }

    pub(super) fn observe(
        &mut self,
        values: &mut Values<'_>,
        reservation: &TermReservation<'_>,
        decoded: Option<DecodedTerms<'_>>,
    ) -> Result<DefinitionFindings, FoldError> {
        let mut findings = self.terms.observe_suffix(
            &mut self.fold,
            reservation,
            decoded,
            &mut self.references,
            |name| values.was_declared(name),
            self.prefix,
        )?;
        values
            .reported_missing
            .try_reserve(findings.missing_values.len())?;
        findings
            .missing_values
            .retain(|&name| values.mark_missing(name));
        Ok(findings)
    }

    pub(super) fn row(&self, row: Row) -> Result<bool, RowDisposition> {
        self.terms
            .admit_row_after(row, self.terms.row_scope(), &self.references, self.prefix)
    }
}

#[cfg(test)]
mod tests {
    use core::num::NonZeroU64;

    use crate::v2::fields::Fields;
    use crate::v2::terms::reserve_verified;
    use crate::v2::{Row, RowDisposition, TermDefinition, ValueReference};

    use super::*;

    #[test]
    fn projected_terms_borrow_value_declarations_and_only_report_new_missing_pairs() {
        let declared = ValueName::of(b"declared before the held region");
        let missing = ValueName::of(b"already reported missing");
        let new_missing = ValueName::of(b"not reported until the held region");
        let observe =
            |dictionary: &mut Dictionary<'_>, values: &mut Values<'_>, id, name: ValueName| {
                let content = [0x84, id, 0x81, 0x82, 7, 1, 1, 1];
                let reservation =
                    reserve_verified(Fields::new(&content), u128::from(id), NonZeroU64::MIN)
                        .unwrap();
                dictionary
                    .observe(
                        values,
                        &reservation,
                        Some(DecodedTerms {
                            terms: vec![TermDefinition::ValueRef(ValueReference {
                                digest: &name.digest,
                                length: name.length,
                            })],
                            languages: Vec::new(),
                        }),
                    )
                    .unwrap()
            };

        let mut values = Values::default();
        values.declare(declared).unwrap();
        let mut settled = Dictionary::new(0);
        assert_eq!(
            observe(&mut settled, &mut values, 0, missing).missing_values,
            [missing]
        );

        let mut held_values = values.suffix();
        let mut held = settled.suffix();
        assert_eq!(
            observe(&mut held, &mut held_values, 1, declared).missing_values,
            [] as [ValueName; 0]
        );
        assert!(matches!(held.term(1), Some(TermValue::ByReference(_))));
        assert_eq!(
            observe(&mut held, &mut held_values, 2, missing).missing_values,
            [] as [ValueName; 0]
        );
        assert_eq!(
            observe(&mut held, &mut held_values, 3, new_missing).missing_values,
            [new_missing]
        );
        assert_eq!(
            observe(&mut held, &mut held_values, 4, new_missing).missing_values,
            [] as [ValueName; 0]
        );

        assert_eq!(settled.terms().next_id(), 1);
        assert_eq!(
            observe(&mut settled, &mut values, 1, new_missing).missing_values,
            [new_missing]
        );
    }

    #[test]
    fn forward_terms_use_only_preceding_value_declarations_and_report_a_missing_pair_once() {
        let content = [0x84, 0, 0x81, 0x82, 7, 1, 1, 1];
        let reservation = reserve_verified(Fields::new(&content), 0, NonZeroU64::MIN).unwrap();
        let name = ValueName::of(b"a referenced value");
        let decode = || DecodedTerms {
            terms: vec![TermDefinition::ValueRef(ValueReference {
                digest: &name.digest,
                length: name.length,
            })],
            languages: Vec::new(),
        };
        let mut values = Values::default();
        let mut first = Dictionary::new(0);
        let mut second = Dictionary::new(1);
        let mut third = Dictionary::new(2);
        let rejected = first
            .observe(&mut values, &reservation, Some(decode()))
            .unwrap();
        assert_eq!(rejected.missing_values, [name]);
        assert_eq!(
            second
                .observe(&mut values, &reservation, Some(decode()))
                .unwrap()
                .missing_values,
            [] as [ValueName; 0],
        );

        values.declare(name).unwrap();
        let admitted = third
            .observe(&mut values, &reservation, Some(decode()))
            .unwrap();
        assert_eq!(admitted.missing_values, [] as [ValueName; 0]);
        assert!(first.references.get(0, first.terms().row_scope()).is_none());
        assert!(
            second
                .references
                .get(0, second.terms().row_scope())
                .is_none()
        );
        assert!(third.references.get(0, third.terms().row_scope()).is_some());

        assert!(matches!(
            third.row(Row::EmptyGraph(0)),
            Err(RowDisposition::PositionConstraint)
        ));
        assert!(matches!(
            third.row(Row::EmptyGraph(1)),
            Err(RowDisposition::ForwardReference)
        ));
    }
}
