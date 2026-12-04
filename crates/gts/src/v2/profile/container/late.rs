// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Compare visible observation content to the whole folds of their exports.

use std::{borrow::Cow, collections::TryReserveError};

use crate::v2::profile::PropertyValues as _;
use crate::v2::{
    BlobEntry, DIGEST_LENGTH, Line, RdfFold, RdfGraph, ReadError, RebuildState, Referent,
    ResolvedLeaf, StateFold, Term, TermId, fields::push,
};
use crate::{FastMap, FastSet};

use super::{
    ContainerCheck,
    facts::{Binding, Facts, Property, Subject, remember, slot},
};

type Digest = [u8; DIGEST_LENGTH];

#[expect(
    clippy::result_large_err,
    reason = "preserve native replay failures without allocating on the refusal path"
)]
pub(super) fn checks(
    file: &RdfGraph<'_>,
    facts: &Facts<'_>,
    offset: usize,
) -> Result<[(ContainerCheck, usize); 3], ReadError> {
    let storage = |error: TryReserveError| ReadError {
        offset,
        failure: error.into(),
    };
    let pairs = export_states(facts).map_err(storage)?;
    let mut failed: [FastSet<TermId>; 3] = Default::default();
    if !pairs.is_empty() {
        let content = Content::read(file, facts).map_err(storage)?;
        for group in pairs.chunk_by(|a, b| a.0 == b.0) {
            let Some(state) = file.read_state(&group[0].0)? else {
                // Missing and unavailable commits are reported by the core.
                continue;
            };
            let comparison = Comparison::new(file, &state).map_err(storage)?;
            for &(_, observation) in group {
                let subject = &facts.subjects[&observation];
                let late = comparison.late(&content, observation, subject);
                for (failed, late) in failed.iter_mut().zip(late) {
                    if late {
                        remember(failed, observation).map_err(storage)?;
                    }
                }
            }
        }
    }
    Ok([
        (ContainerCheck::ObservationLate, failed[0].len()),
        (ContainerCheck::GraphLate, failed[1].len()),
        (ContainerCheck::BlobLate, failed[2].len()),
    ])
}

fn export_states(facts: &Facts<'_>) -> Result<Vec<(Digest, TermId)>, TryReserveError> {
    let mut pairs = Vec::new();
    for (&id, subject) in facts
        .subjects
        .iter()
        .filter(|(_, subject)| subject.observation)
    {
        for export in subject.properties.objects(Property::Export) {
            if let Some(export) = facts.subjects.get(&export)
                && export.export
                && let Binding::OneState(digest) = export.binding
            {
                push(&mut pairs, (digest, id))?;
            }
        }
    }
    pairs.sort_unstable_by_key(|&(digest, id)| (digest, id.index()));
    pairs.dedup();
    Ok(pairs)
}

#[derive(Default)]
struct Content {
    observations: FastMap<TermId, Vec<Line>>,
    annotations: FastMap<TermId, Vec<Line>>,
    graphs: FastMap<TermId, Vec<Line>>,
    blobs: FastMap<TermId, Vec<Digest>>,
}

impl Content {
    fn read(file: &RdfGraph<'_>, facts: &Facts<'_>) -> Result<Self, TryReserveError> {
        let mut content = Self::default();
        let observation = |id| {
            facts
                .subjects
                .get(&id)
                .is_some_and(|subject| subject.observation)
        };
        for line in file
            .rdf
            .lines()
            .filter(|&line| !file.references.visible.hides_line(line))
        {
            match line {
                Line::Quad([subject, _, _], None) if observation(subject) => {
                    push(slot(&mut content.observations, subject)?, line)?;
                }
                Line::ReifierBinding([_, triple], None) => {
                    if let Some(Term::Triple([subject, _, _])) = file.rdf.term(triple)
                        && observation(*subject)
                    {
                        push(slot(&mut content.observations, *subject)?, line)?;
                    }
                }
                Line::Annotation([reifier, _, _], _, None) => {
                    push(slot(&mut content.annotations, reifier)?, line)?;
                }
                Line::Quad(_, Some(graph))
                | Line::ReifierBinding(_, Some(graph))
                | Line::Annotation(_, _, Some(graph))
                | Line::EmptyGraph(graph) => push(slot(&mut content.graphs, graph)?, line)?,
                _ => {}
            }
        }
        for (position, binding) in file.references.bindings.iter().enumerate() {
            if let (ResolvedLeaf::Named(id), Referent::Blob(digest)) =
                (&binding.term, binding.referent)
                && observation(*id)
                && !file.references.visible.hides_binding(position)
            {
                push(slot(&mut content.blobs, *id)?, digest)?;
            }
        }
        Ok(content)
    }
}

struct Comparison<'a, 'data> {
    file_blobs: &'a [BlobEntry<'data>],
    state: &'a StateFold<'data>,
    file_to_state: FastMap<TermId, TermId>,
    blob_bindings: FastSet<(TermId, Digest)>,
    complete_or_unchecked: FastSet<Digest>,
}

impl<'a, 'data> Comparison<'a, 'data> {
    fn new(
        file: &'a RdfGraph<'data>,
        state: &'a StateFold<'data>,
    ) -> Result<Self, TryReserveError> {
        let file_to_state = corresponding_terms(&file.rdf, &state.rdf)?;
        let mut blob_bindings = FastSet::default();
        for binding in &state.references.bindings {
            if let (ResolvedLeaf::Named(id), Referent::Blob(digest)) =
                (&binding.term, binding.referent)
            {
                remember(&mut blob_bindings, (*id, digest))?;
            }
        }
        let mut complete_or_unchecked = FastSet::default();
        for blob in &state.blobs {
            remember(&mut complete_or_unchecked, blob.name.digest)?;
        }
        // A refused recipe is unchecked only if the state has all of its
        // required units. The forward-only not-run outcome does not occur here.
        for rebuild in state.rebuilds.iter().filter(|rebuild| {
            !rebuild.is_value
                && rebuild.has_all_units
                && matches!(rebuild.state, RebuildState::Refused { .. })
        }) {
            remember(&mut complete_or_unchecked, rebuild.name.digest)?;
        }
        Ok(Self {
            file_blobs: &file.blob_set,
            state,
            file_to_state,
            blob_bindings,
            complete_or_unchecked,
        })
    }

    fn late(&self, content: &Content, observation: TermId, subject: &Subject) -> [bool; 3] {
        let observation_late = content
            .observations
            .get(&observation)
            .into_iter()
            .flatten()
            .any(|&line| {
                self.missing_line(line)
                    || match line {
                        Line::ReifierBinding([reifier, _], None) => content
                            .annotations
                            .get(&reifier)
                            .into_iter()
                            .flatten()
                            .any(|&line| self.missing_line(line)),
                        _ => false,
                    }
            });
        let graph_late = subject
            .properties
            .objects(Property::Graph)
            .filter_map(|graph| content.graphs.get(&graph))
            .flatten()
            .any(|&line| self.missing_line(line));
        let blob_late = content
            .blobs
            .get(&observation)
            .into_iter()
            .flatten()
            .any(|digest| self.missing_blob(observation, digest));
        [observation_late, graph_late, blob_late]
    }

    fn missing_line(&self, line: Line) -> bool {
        map_line(line, |id| self.file_to_state.get(&id).copied())
            .is_none_or(|line| !self.state.rdf.contains_line(line))
    }

    fn missing_blob(&self, observation: TermId, digest: &Digest) -> bool {
        if self
            .file_to_state
            .get(&observation)
            .is_none_or(|&id| !self.blob_bindings.contains(&(id, *digest)))
        {
            return true;
        }
        let Some(state) = blob_entry(&self.state.blob_set, digest) else {
            return true;
        };
        if blob_entry(self.file_blobs, digest).is_none_or(|file| {
            file.name != state.name
                || file.present != state.present
                || file.media_types != state.media_types
        }) {
            return true;
        }
        state.present && !self.complete_or_unchecked.contains(digest)
    }
}

fn blob_entry<'a, 'data>(
    entries: &'a [BlobEntry<'data>],
    digest: &Digest,
) -> Option<&'a BlobEntry<'data>> {
    let position = entries
        .binary_search_by_key(digest, |entry| entry.name.digest)
        .ok()?;
    entries.get(position)
}

fn corresponding_terms(
    file: &RdfFold,
    state: &RdfFold,
) -> Result<FastMap<TermId, TermId>, TryReserveError> {
    let terms = state.terms();
    let mut state_to_file = Vec::<Option<TermId>>::new();
    let mut file_to_state = FastMap::default();
    state_to_file.try_reserve_exact(terms.len())?;
    file_to_state.try_reserve(terms.len().min(file.terms().len()))?;
    for (index, term) in terms.enumerate() {
        let file_id =
            map_term(term, |id| state_to_file[id.index()]).and_then(|term| file.find_term(&term));
        state_to_file.push(file_id);
        if let Some(id) = file_id {
            file_to_state.insert(id, TermId::from_index(index));
        }
    }
    Ok(file_to_state)
}

fn map_term<'a>(term: &'a Term<'_>, map: impl Fn(TermId) -> Option<TermId>) -> Option<Term<'a>> {
    Some(match term {
        Term::Iri(iri) => Term::Iri(Cow::Borrowed(iri)),
        Term::Blank { segment, label } => Term::Blank {
            segment: *segment,
            label: Cow::Borrowed(label),
        },
        Term::Typed { lexical, datatype } => Term::Typed {
            lexical: Cow::Borrowed(lexical),
            datatype: map(*datatype)?,
        },
        Term::Language {
            lexical,
            language,
            direction,
        } => Term::Language {
            lexical: Cow::Borrowed(lexical),
            language: Cow::Borrowed(language),
            direction: *direction,
        },
        Term::Triple(terms) => Term::Triple(map_terms(*terms, &map)?),
    })
}

fn map_line(line: Line, map: impl Fn(TermId) -> Option<TermId>) -> Option<Line> {
    let graph = |g: Option<TermId>| g.map_or(Some(None), |id| map(id).map(Some));
    Some(match line {
        Line::Quad(terms, g) => Line::Quad(map_terms(terms, &map)?, graph(g)?),
        Line::ReifierBinding(terms, g) => Line::ReifierBinding(map_terms(terms, &map)?, graph(g)?),
        Line::Annotation(terms, count, g) => {
            Line::Annotation(map_terms(terms, &map)?, count, graph(g)?)
        }
        Line::EmptyGraph(g) => Line::EmptyGraph(map(g)?),
    })
}

fn map_terms<const N: usize>(
    mut terms: [TermId; N],
    map: &impl Fn(TermId) -> Option<TermId>,
) -> Option<[TermId; N]> {
    for term in &mut terms {
        *term = map(*term)?;
    }
    Some(terms)
}
