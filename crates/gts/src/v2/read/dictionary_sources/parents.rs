// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::collections::TryReserveError;

use purrdf_lex::walk::WorkList;

use crate::v2::read::binding_sources::SourceEvidence;
use crate::v2::summary::{ParentDefinition, component_source_key, source_locations};
use crate::v2::{DIGEST_LENGTH, RdfFold, Term, TermId, TripleComponent};
use crate::{FastMap, FastSet};

pub(super) type ParentTerms = FastMap<TermId, Term<'static>>;

// A retained term's metadata uses a fixed charge on every supported target.
const TERM_RECORD_BYTES: u128 = 8 * size_of::<u64>() as u128;

pub(super) struct ParentWalk<'a> {
    pub(super) terms: &'a ParentTerms,
    pub(super) definitions: &'a [ParentDefinition],
    pub(super) payload: &'a [u8],
    pub(super) payload_limit: u64,
    pub(super) location_limit: u64,
}

impl ParentWalk<'_> {
    pub(super) fn select(
        self,
        query: &RdfFold,
        (slot, component): (TripleComponent, TermId),
        key: [u8; DIGEST_LENGTH],
    ) -> Result<Option<Vec<[u64; 2]>>, TryReserveError> {
        let mut remaining = self.payload_limit;
        let mut pending = WorkList::<_, 8>::new();
        pending.try_push((None, slot, key))?;
        let mut locations = FastSet::default();
        let mut visited = FastSet::default();
        let mut matched_components = FastMap::default();
        while let Some((known_term, slot, key)) = pending.pop() {
            let Some(after_lookup) = remaining.checked_sub(self.payload.len() as u64) else {
                return Ok(None);
            };
            remaining = after_lookup;
            let Some(candidates) = source_locations(self.payload, key.into(), self.location_limit)?
            else {
                return Ok(None);
            };
            for location in candidates {
                let Ok(index) = self
                    .definitions
                    .binary_search_by_key(&location, |parent| parent.location)
                else {
                    // A residual location carries no exact parent evidence.
                    return Ok(None);
                };
                let parent = &self.definitions[index];
                let Some(Term::Triple(parts)) = self.terms.get(&parent.term) else {
                    return Ok(None);
                };
                let actual = parts[slot as usize];
                let matches = if let Some(known_term) = known_term {
                    actual == known_term
                } else if let Some(&matches) = matched_components.get(&actual) {
                    matches
                } else {
                    let Some(matches) = exact_component(query, component, self.terms, actual)?
                    else {
                        return Ok(None);
                    };
                    matched_components.try_reserve(1)?;
                    matched_components.insert(actual, matches);
                    matches
                };
                if !matches {
                    continue;
                }
                if !locations.contains(&location) {
                    if locations.len() as u64 >= self.location_limit {
                        return Ok(None);
                    }
                    locations.try_reserve(1)?;
                    locations.insert(location);
                }
                if !visited.contains(&parent.term) {
                    visited.try_reserve(1)?;
                    visited.insert(parent.term);
                    // A triple term can be nested only in the object slot.
                    let slot = TripleComponent::Object;
                    pending.try_push((
                        Some(parent.term),
                        slot,
                        component_source_key(slot as u64, &parent.digest),
                    ))?;
                }
            }
        }
        let mut ordered = Vec::new();
        ordered.try_reserve_exact(locations.len())?;
        ordered.extend(locations);
        ordered.sort_unstable();
        Ok(Some(ordered))
    }
}

/// Keep the parent terms and their dependencies under the read's byte ceiling.
pub(super) fn retain(
    fold: RdfFold,
    entries: &[SourceEvidence<'_>],
    budget: u64,
) -> Result<Option<ParentTerms>, TryReserveError> {
    let lists = || entries.iter().filter_map(|entry| entry.parents.as_deref());
    let mut remaining = u128::from(budget);
    let bytes = lists()
        .map(|parents| parents.len() as u128 * u128::from(ParentDefinition::BYTES))
        .sum();
    let Some(after_parents) = remaining.checked_sub(bytes) else {
        return Ok(None);
    };
    remaining = after_parents;
    let mut needed = FastSet::default();
    let mut pending = WorkList::<_, 8>::new();
    for parent in lists().flatten() {
        pending.try_push(parent.term)?;
        while let Some(id) = pending.pop() {
            if needed.contains(&id) {
                continue;
            }
            let Some(term) = fold.term(id) else {
                return Ok(None);
            };
            let text_bytes = match term {
                Term::Iri(text) => text.len() as u128,
                Term::Blank { label, .. } => label.len() as u128,
                Term::Typed { lexical, datatype } => {
                    pending.try_push(*datatype)?;
                    lexical.len() as u128
                }
                Term::Language {
                    lexical, language, ..
                } => lexical.len() as u128 + language.len() as u128,
                Term::Triple(components) => {
                    for component in components {
                        pending.try_push(*component)?;
                    }
                    0
                }
            };
            let cost = TERM_RECORD_BYTES + text_bytes;
            let Some(next) = remaining.checked_sub(cost) else {
                return Ok(None);
            };
            remaining = next;
            needed.try_reserve(1)?;
            needed.insert(id);
        }
    }
    let mut retained = ParentTerms::default();
    retained.try_reserve(needed.len())?;
    for (index, term) in fold.into_terms().enumerate() {
        let id = TermId::from_index(index);
        if needed.contains(&id) {
            retained.insert(id, term);
        }
    }
    Ok(Some(retained))
}

/// Compare the actual external term with a retained component.
fn exact_component(
    query: &RdfFold,
    root: TermId,
    terms: &ParentTerms,
    component: TermId,
) -> Result<Option<bool>, TryReserveError> {
    let mut pending = WorkList::<_, 8>::new();
    let mut seen = FastSet::default();
    pending.try_push((root, component))?;
    while let Some((left, right)) = pending.pop() {
        if seen.contains(&(left, right)) {
            continue;
        }
        let (Some(left_term), Some(right_term)) = (query.term(left), terms.get(&right)) else {
            return Ok(None);
        };
        match (left_term, right_term) {
            (
                Term::Typed {
                    lexical: a,
                    datatype: left_type,
                },
                Term::Typed {
                    lexical: b,
                    datatype: right_type,
                },
            ) if a == b => pending.try_push((*left_type, *right_type))?,
            (Term::Triple(left_parts), Term::Triple(right_parts)) => {
                for (&a, &b) in left_parts.iter().zip(right_parts) {
                    pending.try_push((a, b))?;
                }
            }
            (a, b) if a == b => {}
            _ => return Ok(Some(false)),
        }
        seen.try_reserve(1)?;
        seen.insert((left, right));
    }
    Ok(Some(true))
}
