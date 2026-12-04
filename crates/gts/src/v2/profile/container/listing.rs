// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Container profile lists over the visible dataset of an ordered whole read.

use std::{collections::TryReserveError, io};

use crate::FastMap;
use crate::v2::profile::PropertyValues as _;
use crate::v2::{FoldError, OrderedContent, SegmentWriteError, Term, TermId, fields::push};

use super::{
    chain,
    facts::{Facts, Property, Subject},
};

/// The export, observation and property lists of a container archive.
///
/// The handles address the originating ordered content. A profile finding does
/// not remove an admitted term or statement from the lists.
#[derive(Debug)]
pub struct ContainerListing {
    exports: Vec<TermId>,
    observations: FastMap<TermId, Vec<TermId>>,
    properties: FastMap<TermId, ObservationObjects>,
}

#[derive(Debug)]
struct ObservationObjects {
    contains: Vec<TermId>,
    managed_predicates: Vec<TermId>,
}

impl ContainerListing {
    /// The exports in chain order, or by term place if they do not form a chain.
    #[must_use]
    pub fn exports(&self) -> &[TermId] {
        &self.exports
    }

    /// The observations of a known export, in resource and term-place order.
    /// An export without observations has an empty list.
    #[must_use]
    pub fn observations(&self, export: TermId) -> Option<&[TermId]> {
        self.observations.get(&export).map(Vec::as_slice)
    }

    /// The admitted `contains` objects of a known observation.
    #[must_use]
    pub fn contains_objects(&self, observation: TermId) -> Option<&[TermId]> {
        self.properties
            .get(&observation)
            .map(|objects| objects.contains.as_slice())
    }

    /// The admitted `managedPredicate` objects of a known observation.
    #[must_use]
    pub fn managed_predicate_objects(&self, observation: TermId) -> Option<&[TermId]> {
        self.properties
            .get(&observation)
            .map(|objects| objects.managed_predicates.as_slice())
    }
}

impl OrderedContent<'_, '_> {
    /// List the container archive terms with this same whole read's term places.
    ///
    /// Uses the visible metadata, retaining malformed but admitted members.
    /// The originating whole read supplies the dictionary, including the
    /// source-identifier order after a labelling refusal. An item-refused read
    /// cannot produce ordered content and therefore has no archive listing.
    /// # Errors
    /// Returns a storage failure or an inconsistency with the read dictionary.
    pub fn container_listing(&self) -> Result<ContainerListing, SegmentWriteError> {
        let facts = Facts::listing(self).map_err(storage)?;
        let exports = export_list(self, &facts)?;
        let ordered = sort_terms(
            facts
                .subjects
                .iter()
                .filter_map(|(&term, subject)| subject.observation.then_some(term)),
            |term| {
                let subject = facts
                    .subjects
                    .get(&term)
                    .ok_or_else(|| missing_place(term))?;
                let resource = subject
                    .properties
                    .objects(Property::Resource)
                    .filter_map(|id| iri(self, id))
                    .min();
                Ok((resource, place(self, term)?))
            },
        )?;
        let mut observations = FastMap::<TermId, Vec<TermId>>::default();
        observations.try_reserve(exports.len()).map_err(storage)?;
        observations.extend(exports.iter().copied().map(|term| (term, Vec::new())));
        let mut properties = FastMap::default();
        properties.try_reserve(ordered.len()).map_err(storage)?;
        for term in ordered {
            let subject = facts
                .subjects
                .get(&term)
                .ok_or_else(|| missing_place(term))?;
            // A malformed observation naming several exports is listed under
            // each export for which its statement is visible.
            for export in subject.properties.objects(Property::Export) {
                if let Some(list) = observations.get_mut(&export) {
                    push(list, term).map_err(storage)?;
                }
            }
            properties.insert(
                term,
                ObservationObjects {
                    contains: property_list(self, subject, Property::Contains)?,
                    managed_predicates: property_list(self, subject, Property::ManagedPredicate)?,
                },
            );
        }
        Ok(ContainerListing {
            exports,
            observations,
            properties,
        })
    }
}

fn export_list(
    order: &OrderedContent<'_, '_>,
    facts: &Facts<'_>,
) -> Result<Vec<TermId>, SegmentWriteError> {
    let exports = || {
        facts
            .subjects
            .iter()
            .filter_map(|(&term, subject)| subject.export.then_some(term))
    };
    if let Some(chain) = chain(facts, exports().count()).map_err(storage)? {
        sort_terms(exports(), |term| {
            chain
                .ranks
                .get(&term)
                .copied()
                .ok_or_else(|| missing_place(term))
        })
    } else {
        sort_terms(exports(), |term| place(order, term))
    }
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum ObjectPlace<'a> {
    Iri(&'a [u8]),
    Other(u64),
}

fn property_list(
    order: &OrderedContent<'_, '_>,
    observation: &Subject,
    property: Property,
) -> Result<Vec<TermId>, SegmentWriteError> {
    sort_terms(observation.properties.objects(property), |term| {
        match iri(order, term) {
            Some(bytes) => Ok(ObjectPlace::Iri(bytes)),
            None => Ok(ObjectPlace::Other(place(order, term)?)),
        }
    })
}

fn iri<'graph>(order: &OrderedContent<'graph, '_>, term: TermId) -> Option<&'graph [u8]> {
    let Term::Iri(text) = order.term(term)? else {
        return None;
    };
    Some(text.as_bytes())
}

fn place(order: &OrderedContent<'_, '_>, term: TermId) -> Result<u64, SegmentWriteError> {
    order.term_place(term).ok_or_else(|| missing_place(term))
}

fn missing_place(term: TermId) -> SegmentWriteError {
    SegmentWriteError::ReferenceTerm(FoldError::TermHandle(term))
}

fn storage(cause: TryReserveError) -> SegmentWriteError {
    io::Error::other(cause).into()
}

fn sort_terms<K: Ord>(
    terms: impl Iterator<Item = TermId>,
    mut key: impl FnMut(TermId) -> Result<K, SegmentWriteError>,
) -> Result<Vec<TermId>, SegmentWriteError> {
    let mut keyed = Vec::new();
    for term in terms {
        push(&mut keyed, (key(term)?, term)).map_err(storage)?;
    }
    keyed.sort_unstable_by(|left, right| left.0.cmp(&right.0));
    let mut ordered = Vec::new();
    ordered.try_reserve_exact(keyed.len()).map_err(storage)?;
    ordered.extend(keyed.into_iter().map(|(_, term)| term));
    Ok(ordered)
}
