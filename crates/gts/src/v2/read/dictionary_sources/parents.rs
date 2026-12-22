// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::collections::TryReserveError;

use purrdf_lex::{allocation::Shared, walk::WorkList};

use crate::v2::summary::{ParentDefinition, component_source_key, source_locations};
use crate::v2::{DIGEST_LENGTH, RdfFold, ReadFailure, Term, TermId, TripleComponent};
use crate::{FastMap, FastSet};

type ParentTerms = FastMap<TermId, Term<'static>>;

/// One index's resolved parent evidence in the arena used for comparison.
#[derive(Clone, Debug)]
pub(in crate::v2) struct RetainedParents(Shared<ParentIndex>);

#[derive(Debug, PartialEq, Eq)]
struct ParentIndex {
    definitions: Vec<ParentDefinition>,
    terms: ParentTerms,
    bytes: u64,
}

impl PartialEq for RetainedParents {
    fn eq(&self, other: &Self) -> bool {
        self.0.as_ref() == other.0.as_ref()
    }
}

impl Eq for RetainedParents {}

impl RetainedParents {
    pub(in crate::v2) fn capture(
        definitions: Vec<ParentDefinition>,
        (fold, prefix): (&RdfFold, Option<&RdfFold>),
        budget: u64,
    ) -> Result<Option<Self>, ReadFailure> {
        let term = |id| fold.term_after(id, prefix);
        let Some((needed, bytes)) = needed_terms(definitions.iter(), term, budget)? else {
            return Ok(None);
        };
        let mut terms = ParentTerms::default();
        terms.try_reserve(needed.len())?;
        for id in needed {
            let value = term(id).ok_or(ReadFailure::MissingContent)?;
            terms.insert(id, value.try_copy().map_err(ReadFailure::Fold)?);
        }
        let index = ParentIndex {
            definitions,
            terms,
            bytes,
        };
        Shared::try_new(index)
            .map(Self)
            .map(Some)
            .map_err(ReadFailure::DictionarySelectionAllocation)
    }

    pub(in crate::v2) fn bytes(&self) -> u64 {
        self.0.bytes
    }

    pub(super) fn evidence(&self) -> (&[ParentDefinition], &ParentTerms) {
        (&self.0.definitions, &self.0.terms)
    }
}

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

fn needed_terms<'a, 'fold>(
    parents: impl Iterator<Item = &'a ParentDefinition>,
    term: impl Fn(TermId) -> Option<&'fold Term<'fold>>,
    budget: u64,
) -> Result<Option<(FastSet<TermId>, u64)>, TryReserveError> {
    let mut remaining = u128::from(budget);
    let mut needed = FastSet::default();
    let mut pending = WorkList::<_, 8>::new();
    for parent in parents {
        let Some(after_parent) = remaining.checked_sub(u128::from(ParentDefinition::BYTES)) else {
            return Ok(None);
        };
        remaining = after_parent;
        pending.try_push(parent.term)?;
        while let Some(id) = pending.pop() {
            if needed.contains(&id) {
                continue;
            }
            let Some(term) = term(id) else {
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
    // The remaining balance never exceeds the u64 budget.
    Ok(Some((needed, budget - remaining as u64)))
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

#[cfg(test)]
mod tests {
    use core::num::NonZeroUsize;

    use super::*;
    use crate::v2::summary::definition_source_key;
    use crate::v2::{
        DictionarySourceProbe, Line, PayloadReuse, PostingGroup, ReadLimits, SegmentWriter,
        SignatureInputs, SourceDecision, SourceIndex, SourceIndexFamily, SourceIndexRead,
        SourceIndexRequest, SourceSelectionProbe, SummaryLaw, TermKey,
    };

    /// The second index has identical positions and terms but its own parent charge.
    #[test]
    fn ancestor_retention_is_bounded_across_segments() {
        let spellings = ["urn:a", "urn:b", "urn:c"];
        let mut fold = RdfFold::default();
        let terms = spellings.map(|iri| fold.intern_term(Term::Iri(iri.into())).unwrap());
        let triple = fold.intern_term(Term::Triple(terms)).unwrap();
        fold.add_line(Line::Quad([terms[0], terms[1], triple], None))
            .unwrap();

        let segments = spellings.map(|iri| TermKey::Iri(iri).digest());
        let triple_digest = TermKey::Triple(segments).digest();
        let posting = |key: [u8; DIGEST_LENGTH], ordinal| PostingGroup {
            key: key.to_vec(),
            position: 0,
            ordinals: vec![ordinal],
        };
        let mut groups: Vec<_> = segments
            .iter()
            .enumerate()
            .flat_map(|(slot, digest)| {
                [
                    posting(definition_source_key(digest), slot as u64),
                    posting(component_source_key(slot as u64, digest), 3),
                ]
            })
            .collect();
        groups.push(posting(definition_source_key(&triple_digest), 3));
        groups.sort_unstable_by(|left, right| left.key.cmp(&right.key));
        let mut writer = SegmentWriter::new_reusing(Vec::new(), PayloadReuse::new(0, 0)).unwrap();
        writer.add_rdf(&fold).unwrap();
        writer
            .add_source_index(&SourceIndex {
                family: SourceIndexFamily::Dictionary,
                law: SummaryLaw::Candidate,
                first_frame: 0,
                frame_count: 1,
                groups,
            })
            .unwrap();
        let segment = writer.into_inner();
        let file = [segment.as_slice(), segment.as_slice()].concat();
        let audience = b"example";
        let count = 2 * (ParentDefinition::BYTES + 4 * TERM_RECORD_BYTES as u64 + 15);
        for (budget, second) in [
            (count, SourceDecision::Order),
            (count - 1, SourceDecision::Scan),
        ] {
            let mut limits = ReadLimits::default();
            limits.second_generation.payload.decoded_bytes_per_read = budget;
            let whole = SourceIndexRead::prepare(
                &file,
                limits,
                &SignatureInputs::default(),
                None,
                audience,
            )
            .unwrap();
            let forward = SourceIndexRead::prepare_forward(
                &file,
                NonZeroUsize::MIN,
                limits,
                SignatureInputs::default(),
                None,
                audience,
            )
            .unwrap();
            let indexes: Vec<_> = whole.indexes(audience).collect();
            assert_eq!(indexes.len(), 2);
            assert!(forward.indexes(audience).eq(indexes.iter().copied()));
            assert_eq!(indexes[0].position, indexes[1].position);
            assert_ne!(indexes[0].segment, indexes[1].segment);
            for directory in [&whole, &forward] {
                for (index, expected) in indexes.iter().zip([SourceDecision::Order, second]) {
                    let select = |probe| {
                        directory
                            .select_index(
                                audience,
                                SourceIndexRequest {
                                    segment: index.segment,
                                    position: index.position,
                                    probe,
                                    payload_limit: u64::MAX,
                                    location_limit: 1,
                                },
                            )
                            .unwrap()
                            .plan
                    };
                    let direct = select(SourceSelectionProbe::Dictionary(
                        &fold,
                        DictionarySourceProbe::Definition(triple),
                    ));
                    assert_eq!(direct.locations, [[0, 3]]);
                    let plan = select(SourceSelectionProbe::DictionaryAncestors(
                        &fold,
                        TripleComponent::Object,
                        terms[2],
                    ));
                    assert_eq!(plan.decision, expected);
                    let locations: &[[u64; 2]] = if expected == SourceDecision::Scan {
                        &[]
                    } else {
                        &[[0, 3]]
                    };
                    assert_eq!(plan.locations, locations);
                }
            }
        }
    }
}
