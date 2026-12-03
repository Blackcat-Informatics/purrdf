// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Occurrence-level comparison of first-generation and mapped visibility.

use super::{
    file::{BlobOccurrence, FrameWitness, MappedFile, SegmentWitness, VisibilityWitness},
    rows::Row,
    suppress::Selection,
    terms::{SourceTerm, SourceTerms},
};

pub(super) fn mismatch_offset(mapped: &MappedFile<'_>) -> Option<u64> {
    let source = &mapped.witness;
    let mismatch = source.segments.iter().any(|segment| {
        segment.frames.iter().any(|frame| {
            frame.rows.iter().any(|(row, image)| {
                source_hides_row(source, segment, frame, row)
                    != mapped.references.visible.hides_line(*image)
            }) || frame.blobs.iter().any(|blob| {
                source_hides_blob(source, frame, blob) != result_hides_blob(mapped, source, blob)
            })
        })
    });
    mismatch.then(|| collision_offset(source).unwrap_or(0))
}

fn source_hides_row(
    source: &VisibilityWitness,
    row_segment: &SegmentWitness,
    row_frame: &FrameWitness,
    row: &Row,
) -> bool {
    source.segments.iter().any(|directive_segment| {
        directive_segment.directives.iter().any(|directive| {
            directive
                .targets
                .iter()
                .any(|target| match &target.selection {
                    Selection::Term(id) => row_ids(row)
                        .any(|row_id| term_contains(row_segment, row_id, directive_segment, *id)),
                    Selection::Quad(terms, graph) => {
                        matches!(row, Row::Quad { terms: row_terms, graph: row_graph }
                        if equal_ids(row_segment, row_terms[0], directive_segment, terms[0])
                            && equal_ids(row_segment, row_terms[1], directive_segment, terms[1])
                            && equal_ids(row_segment, row_terms[2], directive_segment, terms[2])
                            && equal_optional(row_segment, *row_graph, directive_segment, *graph))
                    }
                    Selection::Reifier(id) => match row {
                        Row::Reifies { reifier, .. } => {
                            equal_ids(row_segment, *reifier, directive_segment, *id)
                        }
                        Row::Annotation { terms, .. } => {
                            equal_ids(row_segment, terms[0], directive_segment, *id)
                        }
                        Row::Quad { .. } => false,
                    },
                    Selection::Frame(id) => source
                        .digests
                        .bytes(id)
                        .is_some_and(|id| id == &row_frame.id),
                    Selection::Blob(_) => false,
                })
        })
    })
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
    image
        .held
        .is_some_and(|name| mapped.references.visible.hides_blob(&name.digest))
        || image
            .node
            .is_some_and(|node| mapped.references.visible.hides_term(node))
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
) -> bool {
    match (left_id, right_id) {
        (Some(left_id), Some(right_id)) => equal_ids(left, left_id, right, right_id),
        (None, None) => true,
        _ => false,
    }
}

fn term_contains(
    haystack: &SegmentWitness,
    haystack_id: usize,
    needle: &SegmentWitness,
    needle_id: usize,
) -> bool {
    if equal_ids(haystack, haystack_id, needle, needle_id) {
        return true;
    }
    match haystack.terms.get(haystack_id) {
        Some(SourceTerm::Triple(ids)) => ids
            .iter()
            .any(|id| term_contains(haystack, *id, needle, needle_id)),
        _ => false,
    }
}

fn equal_ids(
    left: &SegmentWitness,
    left_id: usize,
    right: &SegmentWitness,
    right_id: usize,
) -> bool {
    equal_terms(&left.terms, left_id, &right.terms, right_id)
}

fn equal_terms(left: &SourceTerms, left_id: usize, right: &SourceTerms, right_id: usize) -> bool {
    match (left.get(left_id), right.get(right_id)) {
        (Some(SourceTerm::Iri(left)), Some(SourceTerm::Iri(right))) => left == right,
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
            left_lexical == right_lexical
                && left_language == right_language
                && left_direction == right_direction
                && match (left_datatype, right_datatype) {
                    (Some(left_id), Some(right_id)) => {
                        equal_terms(left, *left_id, right, *right_id)
                    }
                    (None, None) => true,
                    _ => false,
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
        ) => left_scope == right_scope && left_label == right_label,
        (Some(SourceTerm::Triple(left_ids)), Some(SourceTerm::Triple(right_ids))) => left_ids
            .iter()
            .zip(right_ids)
            .all(|(left_id, right_id)| equal_terms(left, *left_id, right, *right_id)),
        _ => false,
    }
}

fn collision_offset(source: &VisibilityWitness) -> Option<u64> {
    let mut occurrences = Vec::new();
    for (segment_index, segment) in source.segments.iter().enumerate() {
        for (term_index, entry) in segment.terms.entries().iter().enumerate() {
            occurrences.push((entry.offset, entry.position, segment_index, term_index));
        }
    }
    occurrences.sort_unstable_by_key(|entry| (entry.0, entry.1));
    for &(offset, _, segment_index, term_index) in &occurrences {
        let segment = &source.segments[segment_index];
        let image = segment.mapped_terms[term_index];
        if occurrences
            .iter()
            .any(|&(_, _, other_segment, other_term)| {
                let other = &source.segments[other_segment];
                other.mapped_terms[other_term] == image
                    && !equal_ids(segment, term_index, other, other_term)
            })
        {
            return Some(offset);
        }
    }
    None
}
