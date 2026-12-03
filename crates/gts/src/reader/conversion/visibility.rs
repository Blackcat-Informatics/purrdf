// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Occurrence-level comparison of first-generation and mapped visibility.

use std::collections::TryReserveError;

use crate::FastSet;

use super::{
    blobs::DigestField,
    file::{BlobOccurrence, FrameWitness, MappedFile, SegmentWitness, VisibilityWitness},
    rows::Row,
    suppress::Selection,
    terms::{SourceTerm, SourceTerms},
};

pub(super) fn mismatch_offset(mapped: &MappedFile<'_>) -> Result<Option<u64>, TryReserveError> {
    let source = &mapped.witness;
    for segment in &source.segments {
        for frame in &segment.frames {
            for (row, image) in &frame.rows {
                if source_hides_row(source, segment, row)?
                    != mapped.references.visible.hides_line(*image)
                {
                    return Ok(Some(collision_offset(source)?.unwrap_or(0)));
                }
            }
            for blob in &frame.blobs {
                if source_hides_blob(source, frame, blob) != result_hides_blob(mapped, source, blob)
                {
                    return Ok(Some(collision_offset(source)?.unwrap_or(0)));
                }
            }
        }
    }
    Ok(None)
}

fn source_hides_row(
    source: &VisibilityWitness,
    row_segment: &SegmentWitness,
    row: &Row,
) -> Result<bool, TryReserveError> {
    for directive_segment in &source.segments {
        for directive in &directive_segment.directives {
            for target in &directive.targets {
                let hides = match &target.selection {
                    Selection::Term(id) => {
                        row_contains_term(row_segment, row, directive_segment, *id)?
                    }
                    Selection::Quad(terms, graph) => match row {
                        Row::Quad {
                            terms: row_terms,
                            graph: row_graph,
                        } => {
                            equal_ids(row_segment, row_terms[0], directive_segment, terms[0])?
                                && equal_ids(
                                    row_segment,
                                    row_terms[1],
                                    directive_segment,
                                    terms[1],
                                )?
                                && equal_ids(
                                    row_segment,
                                    row_terms[2],
                                    directive_segment,
                                    terms[2],
                                )?
                                && equal_optional(
                                    row_segment,
                                    *row_graph,
                                    directive_segment,
                                    *graph,
                                )?
                        }
                        _ => false,
                    },
                    Selection::Reifier(id) => match row {
                        Row::Reifies { reifier, .. } => {
                            equal_ids(row_segment, *reifier, directive_segment, *id)?
                        }
                        Row::Annotation { terms, .. } => {
                            equal_ids(row_segment, terms[0], directive_segment, *id)?
                        }
                        Row::Quad { .. } => false,
                    },
                    Selection::Frame(id) => named_frame_holds_row(source, id, row_segment, row)?,
                    Selection::Blob(_) => false,
                };
                if hides {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

fn row_contains_term(
    row_segment: &SegmentWitness,
    row: &Row,
    target_segment: &SegmentWitness,
    target_id: usize,
) -> Result<bool, TryReserveError> {
    if let Row::Reifies { triple, .. } = row
        && let Some(SourceTerm::Triple(target)) = target_segment.terms.get(target_id)
        && equal_triple(row_segment, *triple, target_segment, *target)?
    {
        return Ok(true);
    }
    for row_id in row_ids(row) {
        if term_contains(row_segment, row_id, target_segment, target_id)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn named_frame_holds_row(
    source: &VisibilityWitness,
    target: &DigestField,
    row_segment: &SegmentWitness,
    row: &Row,
) -> Result<bool, TryReserveError> {
    let Some(target) = source.digests.bytes(target) else {
        return Ok(false);
    };
    for target_segment in &source.segments {
        for frame in &target_segment.frames {
            if frame.id != *target {
                continue;
            }
            for (target_row, _) in &frame.rows {
                if equal_rows(row_segment, row, target_segment, target_row)? {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

fn equal_rows(
    left_terms: &SegmentWitness,
    left: &Row,
    right_terms: &SegmentWitness,
    right: &Row,
) -> Result<bool, TryReserveError> {
    match (left, right) {
        (
            Row::Quad {
                terms: left,
                graph: left_graph,
            },
            Row::Quad {
                terms: right,
                graph: right_graph,
            },
        )
        | (
            Row::Annotation {
                terms: left,
                graph: left_graph,
            },
            Row::Annotation {
                terms: right,
                graph: right_graph,
            },
        ) => Ok(equal_triple(left_terms, *left, right_terms, *right)?
            && equal_optional(left_terms, *left_graph, right_terms, *right_graph)?),
        (
            Row::Reifies {
                reifier: left_reifier,
                triple: left,
                graph: left_graph,
            },
            Row::Reifies {
                reifier: right_reifier,
                triple: right,
                graph: right_graph,
            },
        ) => Ok(
            equal_ids(left_terms, *left_reifier, right_terms, *right_reifier)?
                && equal_triple(left_terms, *left, right_terms, *right)?
                && equal_optional(left_terms, *left_graph, right_terms, *right_graph)?,
        ),
        _ => Ok(false),
    }
}

fn equal_triple(
    left: &SegmentWitness,
    left_ids: [usize; 3],
    right: &SegmentWitness,
    right_ids: [usize; 3],
) -> Result<bool, TryReserveError> {
    for (left_id, right_id) in left_ids.into_iter().zip(right_ids) {
        if !equal_ids(left, left_id, right, right_id)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn source_hides_blob(
    source: &VisibilityWitness,
    frame: &FrameWitness,
    occurrence: &BlobOccurrence,
) -> bool {
    let declared = &source.blobs[occurrence.index].digest;
    source.segments.iter().any(|segment| {
        segment.directives.iter().any(|directive| {
            directive
                .targets
                .iter()
                .any(|target| match &target.selection {
                    Selection::Frame(id) => {
                        source.digests.bytes(id).is_some_and(|id| id == &frame.id)
                    }
                    Selection::Blob(id) => source.digests.resolve(id.clone()) == *declared,
                    Selection::Term(_) | Selection::Quad(..) | Selection::Reifier(_) => false,
                })
        })
    })
}

fn result_hides_blob(
    mapped: &MappedFile<'_>,
    source: &VisibilityWitness,
    occurrence: &BlobOccurrence,
) -> bool {
    let image = source.blobs[occurrence.index].image;
    if occurrence.held_bytes {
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

fn equal_optional(
    left: &SegmentWitness,
    left_id: Option<usize>,
    right: &SegmentWitness,
    right_id: Option<usize>,
) -> Result<bool, TryReserveError> {
    match (left_id, right_id) {
        (Some(left_id), Some(right_id)) => equal_ids(left, left_id, right, right_id),
        (None, None) => Ok(true),
        _ => Ok(false),
    }
}

fn term_contains(
    haystack: &SegmentWitness,
    haystack_id: usize,
    needle: &SegmentWitness,
    needle_id: usize,
) -> Result<bool, TryReserveError> {
    let mut visited = Vec::new();
    visited.try_reserve_exact(haystack.terms.entries().len())?;
    visited.resize(haystack.terms.entries().len(), false);
    let mut pending = Vec::new();
    pending.try_reserve(1)?;
    pending.push(haystack_id);
    while let Some(id) = pending.pop() {
        let Some(seen) = visited.get_mut(id) else {
            continue;
        };
        if *seen {
            continue;
        }
        *seen = true;
        if equal_ids(haystack, id, needle, needle_id)? {
            return Ok(true);
        }
        if let Some(SourceTerm::Triple(ids)) = haystack.terms.get(id) {
            pending.try_reserve(ids.len())?;
            pending.extend(ids);
        }
    }
    Ok(false)
}

fn equal_ids(
    left: &SegmentWitness,
    left_id: usize,
    right: &SegmentWitness,
    right_id: usize,
) -> Result<bool, TryReserveError> {
    equal_terms(&left.terms, left_id, &right.terms, right_id)
}

fn equal_terms(
    left: &SourceTerms,
    left_id: usize,
    right: &SourceTerms,
    right_id: usize,
) -> Result<bool, TryReserveError> {
    let mut pending = Vec::new();
    pending.try_reserve(1)?;
    pending.push((left_id, right_id));
    let mut visited = FastSet::default();
    visited.try_reserve(1)?;
    while let Some((left_id, right_id)) = pending.pop() {
        if !visited.insert((left_id, right_id)) {
            continue;
        }
        match (left.get(left_id), right.get(right_id)) {
            (Some(SourceTerm::Iri(left)), Some(SourceTerm::Iri(right))) => {
                if left != right {
                    return Ok(false);
                }
            }
            (
                Some(SourceTerm::Literal {
                    lexical: left_lexical,
                    datatype: left_datatype,
                    language: left_language,
                    direction: left_direction,
                }),
                Some(SourceTerm::Literal {
                    lexical: right_lexical,
                    datatype: right_datatype,
                    language: right_language,
                    direction: right_direction,
                }),
            ) => {
                if left_lexical != right_lexical
                    || left_language != right_language
                    || left_direction != right_direction
                    || effective_datatype(
                        left,
                        *left_datatype,
                        left_language.as_deref(),
                        *left_direction,
                    ) != effective_datatype(
                        right,
                        *right_datatype,
                        right_language.as_deref(),
                        *right_direction,
                    )
                {
                    return Ok(false);
                }
            }
            (
                Some(SourceTerm::Blank {
                    scope: left_scope,
                    label: left_label,
                }),
                Some(SourceTerm::Blank {
                    scope: right_scope,
                    label: right_label,
                }),
            ) => {
                if left_scope != right_scope || left_label != right_label {
                    return Ok(false);
                }
            }
            (Some(SourceTerm::Triple(left_ids)), Some(SourceTerm::Triple(right_ids))) => {
                visited.try_reserve(left_ids.len())?;
                pending.try_reserve(left_ids.len())?;
                pending.extend(left_ids.iter().copied().zip(right_ids.iter().copied()));
            }
            _ => return Ok(false),
        }
    }
    Ok(true)
}

fn effective_datatype<'a>(
    terms: &'a SourceTerms,
    datatype: Option<usize>,
    language: Option<&str>,
    direction: Option<crate::v2::LiteralDirection>,
) -> Option<&'a str> {
    if language.is_some() {
        return Some(purrdf_iri::vocab::language_datatype_iri(
            direction.is_some(),
        ));
    }
    match datatype {
        Some(id) => match terms.get(id) {
            Some(SourceTerm::Iri(iri)) => Some(iri),
            _ => None,
        },
        None => Some(purrdf_xsd::datatype::XSD_STRING),
    }
}

fn collision_offset(source: &VisibilityWitness) -> Result<Option<u64>, TryReserveError> {
    let mut occurrences = Vec::new();
    for (segment_index, segment) in source.segments.iter().enumerate() {
        occurrences.try_reserve(segment.terms.entries().len())?;
        for (term_index, entry) in segment.terms.entries().iter().enumerate() {
            occurrences.push((entry.offset, entry.position, segment_index, term_index));
        }
    }
    occurrences.sort_unstable_by_key(|entry| (entry.0, entry.1));
    for &(offset, _, segment_index, term_index) in &occurrences {
        let segment = &source.segments[segment_index];
        let image = segment.mapped_terms[term_index];
        for &(_, _, other_segment, other_term) in &occurrences {
            let other = &source.segments[other_segment];
            if other.mapped_terms[other_term] == image
                && !equal_ids(segment, term_index, other, other_term)?
            {
                return Ok(Some(offset));
            }
        }
    }
    Ok(None)
}
