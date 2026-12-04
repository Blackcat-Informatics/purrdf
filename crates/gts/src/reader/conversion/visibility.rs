// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Occurrence-level comparison of first-generation and mapped visibility.

use std::{collections::TryReserveError, hash::Hash};

use super::{
    blobs::{Digest, DigestField, HeldDigests},
    file::{BlobOccurrence, MappedFile, VisibilityWitness},
    rows::Row,
    suppress::Selection,
    terms::{Blank, SourceTerm},
};
use crate::{FastMap, FastSet, v2::LiteralDirection};

pub(super) fn mismatch_offset(mapped: &MappedFile<'_>) -> Result<Option<u64>, TryReserveError> {
    let source = &mapped.witness;
    if mapped.references.suppressions.is_empty()
        && source
            .segments
            .iter()
            .all(|s| s.directives.iter().all(|d| d.targets.is_empty()))
    {
        return Ok(None);
    }
    let terms = SourceIds::build(source)?;
    let selected = Selections::build(source, &terms)?;
    let mut hidden_blobs = Vec::new();
    hidden_blobs.try_reserve_exact(source.blobs.len())?;
    hidden_blobs.extend(source.blobs.iter().map(|blob| {
        selected
            .blobs
            .contains(&digest_key(&source.digests, &blob.digest))
    }));
    for (segment, ids) in source.segments.iter().zip(&terms.segments) {
        for frame in &segment.frames {
            for (row, image) in &frame.rows {
                if selected.hides_row(&source_row(row, ids))
                    != mapped.references.visible.hides_line(*image)
                {
                    return collision_offset(source, &terms);
                }
            }
            for blob in &frame.blobs {
                let hidden = selected.frames.contains(&frame.id) || hidden_blobs[blob.index];
                if hidden != result_hides_blob(mapped, source, blob) {
                    return collision_offset(source, &terms);
                }
            }
        }
    }
    Ok(None)
}

/// The source's value equality differs from equality of the mapped terms.
/// Intern child identities before parents so repeated or deeply nested quoted
/// terms require neither pairwise walks nor recursion.
#[derive(PartialEq, Eq, Hash)]
enum SourceKey<'a> {
    Iri(&'a str),
    Literal(&'a str, usize, Option<&'a str>, Option<LiteralDirection>),
    Blank(u64, &'a Blank),
    Triple([usize; 3]),
}

struct SourceIds {
    segments: Vec<Vec<usize>>,
    children: Vec<Option<[usize; 3]>>,
}

impl SourceIds {
    fn build(source: &VisibilityWitness) -> Result<Self, TryReserveError> {
        let mut unique = FastMap::default();
        let mut children = Vec::new();
        // These are the implicit S1 datatypes. An explicit IRI with the same
        // text receives the same identity when it occurs in a segment.
        let datatypes = [
            purrdf_xsd::datatype::XSD_STRING,
            purrdf_iri::vocab::language_datatype_iri(false),
            purrdf_iri::vocab::language_datatype_iri(true),
        ];
        unique.try_reserve(datatypes.len())?;
        children.try_reserve_exact(datatypes.len())?;
        for (id, iri) in datatypes.into_iter().enumerate() {
            unique.insert(SourceKey::Iri(iri), id);
            children.push(None);
        }
        let mut segments = Vec::new();
        segments.try_reserve_exact(source.segments.len())?;
        for segment in &source.segments {
            let mut ids = Vec::new();
            ids.try_reserve_exact(segment.terms.entries().len())?;
            for entry in segment.terms.entries() {
                let key = match &entry.term {
                    SourceTerm::Iri(iri) => SourceKey::Iri(iri),
                    SourceTerm::Blank { scope, label } => SourceKey::Blank(*scope, label),
                    SourceTerm::Triple(parts) => SourceKey::Triple(parts.map(|id| ids[id])),
                    SourceTerm::Literal {
                        lexical,
                        datatype,
                        language,
                        direction,
                    } => {
                        let datatype = if language.is_some() {
                            1 + usize::from(direction.is_some())
                        } else {
                            datatype.map_or(0, |id| ids[id])
                        };
                        SourceKey::Literal(lexical, datatype, language.as_deref(), *direction)
                    }
                };
                let id = if let Some(&id) = unique.get(&key) {
                    id
                } else {
                    let id = children.len();
                    children.try_reserve(1)?;
                    children.push(match key {
                        SourceKey::Triple(parts) => Some(parts),
                        _ => None,
                    });
                    unique.try_reserve(1)?;
                    unique.insert(key, id);
                    id
                };
                ids.push(id);
            }
            segments.push(ids);
        }
        Ok(Self { segments, children })
    }
}

#[derive(PartialEq, Eq, Hash)]
enum DigestKey<'a> {
    Bytes(&'a Digest),
    Text(&'a str),
}

fn digest_key<'a>(held: &'a HeldDigests, field: &'a DigestField) -> DigestKey<'a> {
    match field {
        DigestField::Bytes(digest) => DigestKey::Bytes(digest),
        DigestField::Text(text) => held
            .bytes(field)
            .map_or(DigestKey::Text(text), DigestKey::Bytes),
    }
}

struct Selections<'a> {
    hidden_terms: Vec<bool>,
    triples: FastSet<[usize; 3]>,
    reifiers: FastSet<usize>,
    rows: FastSet<Row>,
    frames: FastSet<Digest>,
    blobs: FastSet<DigestKey<'a>>,
}

fn insert<T: Hash + Eq>(set: &mut FastSet<T>, item: T) -> Result<(), TryReserveError> {
    if !set.contains(&item) {
        set.try_reserve(1)?;
        set.insert(item);
    }
    Ok(())
}

impl<'a> Selections<'a> {
    fn build(source: &'a VisibilityWitness, terms: &SourceIds) -> Result<Self, TryReserveError> {
        let mut selected = Self {
            hidden_terms: Vec::new(),
            triples: FastSet::default(),
            reifiers: FastSet::default(),
            rows: FastSet::default(),
            frames: FastSet::default(),
            blobs: FastSet::default(),
        };
        selected
            .hidden_terms
            .try_reserve_exact(terms.children.len())?;
        selected.hidden_terms.resize(terms.children.len(), false);
        for (segment, ids) in source.segments.iter().zip(&terms.segments) {
            for directive in &segment.directives {
                for target in &directive.targets {
                    match &target.selection {
                        Selection::Term(id) => {
                            let id = ids[*id];
                            selected.hidden_terms[id] = true;
                            if let Some(triple) = terms.children[id] {
                                insert(&mut selected.triples, triple)?;
                            }
                        }
                        Selection::Quad(parts, graph) => insert(
                            &mut selected.rows,
                            Row::Quad {
                                terms: parts.map(|id| ids[id]),
                                graph: graph.map(|id| ids[id]),
                            },
                        )?,
                        Selection::Reifier(id) => insert(&mut selected.reifiers, ids[*id])?,
                        Selection::Frame(field) => {
                            if let Some(id) = source.digests.bytes(field) {
                                insert(&mut selected.frames, *id)?;
                            }
                        }
                        Selection::Blob(field) => {
                            insert(&mut selected.blobs, digest_key(&source.digests, field))?;
                        }
                    }
                }
            }
        }
        for (id, children) in terms.children.iter().enumerate() {
            if children
                .is_some_and(|parts| parts.into_iter().any(|part| selected.hidden_terms[part]))
            {
                selected.hidden_terms[id] = true;
            }
        }
        if !selected.frames.is_empty() {
            for (segment, ids) in source.segments.iter().zip(&terms.segments) {
                for frame in &segment.frames {
                    if selected.frames.contains(&frame.id) {
                        for (row, _) in &frame.rows {
                            insert(&mut selected.rows, source_row(row, ids))?;
                        }
                    }
                }
            }
        }
        Ok(selected)
    }

    fn hides_row(&self, row: &Row) -> bool {
        self.rows.contains(row)
            || row_ids(row).any(|id| self.hidden_terms[id])
            || match row {
                Row::Reifies {
                    reifier, triple, ..
                } => self.reifiers.contains(reifier) || self.triples.contains(triple),
                Row::Annotation { terms, .. } => self.reifiers.contains(&terms[0]),
                Row::Quad { .. } => false,
            }
    }
}

fn source_row(row: &Row, ids: &[usize]) -> Row {
    let value = |id| ids[id];
    match row {
        Row::Quad { terms, graph } => Row::Quad {
            terms: terms.map(value),
            graph: graph.map(value),
        },
        Row::Reifies {
            reifier,
            triple,
            graph,
        } => Row::Reifies {
            reifier: value(*reifier),
            triple: triple.map(value),
            graph: graph.map(value),
        },
        Row::Annotation { terms, graph } => Row::Annotation {
            terms: terms.map(value),
            graph: graph.map(value),
        },
    }
}

fn result_hides_blob(
    mapped: &MappedFile<'_>,
    source: &VisibilityWitness,
    occurrence: &BlobOccurrence,
) -> bool {
    let image = source.blobs[occurrence.index].image;
    if occurrence.held_bytes || image.node.is_none() {
        image
            .held
            .is_some_and(|name| mapped.references.visible.hides_blob(&name.digest))
    } else {
        image
            .node
            .is_some_and(|node| mapped.references.visible.hides_term(node))
    }
}

fn row_ids(row: &Row) -> impl Iterator<Item = usize> {
    let ids = match row {
        Row::Quad { terms, graph } | Row::Annotation { terms, graph } => {
            [Some(terms[0]), Some(terms[1]), Some(terms[2]), *graph, None]
        }
        Row::Reifies {
            reifier,
            triple,
            graph,
        } => [
            Some(*reifier),
            Some(triple[0]),
            Some(triple[1]),
            Some(triple[2]),
            *graph,
        ],
    };
    ids.into_iter().flatten()
}

fn collision_offset(
    source: &VisibilityWitness,
    terms: &SourceIds,
) -> Result<Option<u64>, TryReserveError> {
    let mut first = FastMap::default();
    let mut earliest = None;
    for (segment, ids) in source.segments.iter().zip(&terms.segments) {
        for ((&image, &id), entry) in segment
            .mapped_terms
            .iter()
            .zip(ids)
            .zip(segment.terms.entries())
        {
            if let Some(&(representative, offset)) = first.get(&image) {
                if representative != id {
                    earliest = Some(earliest.map_or(offset, |other: u64| other.min(offset)));
                }
            } else {
                first.try_reserve(1)?;
                first.insert(image, (id, entry.offset));
            }
        }
    }
    Ok(Some(earliest.unwrap_or(0)))
}
