// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::borrow::Cow;

use purrdf_core::ir::validate::validate_iri_with_memory;
use purrdf_core::ownership::OwnedOrBorrowed;
use purrdf_core::{LiteralComponentError, LossLedger, RdfLiteral};
use purrdf_gts::v2::snapshot::SnapshotProjection;
use purrdf_gts::v2::{Line, LiteralDirection, RdfFold, Term, TermId};
use purrdf_iri::langtag;
use purrdf_lex::allocation::{Memory, Resident};

use super::generation_two::read_diagnostic;
use crate::gts_language_fold::{FoldSite, record_language_fold_loss};
use crate::{RdfDiagnostic, RdfLocation, RdfTextDirection};

/// A strict RDF 1.2 conversion of a bytewise GTS snapshot projection.
#[derive(Debug)]
#[non_exhaustive]
pub struct SnapshotDataset<'a> {
    import: OwnedOrBorrowed<'a, RdfFold>,
    /// Original and normalized language tags with their projection term indices.
    pub losses: LossLedger,
    /// Additional bytewise quads that normalize to the same RDF quad.
    pub coalesced_quads: usize,
}

impl SnapshotDataset<'_> {
    /// Admitted terms, distinct quads and explicitly empty named graphs.
    /// Term handles, including triple components, resolve in this import.
    #[must_use]
    pub fn import(&self) -> &RdfFold {
        &self.import
    }
}

/// Convert a projected import under P3 §10a.3. Literal lexical forms remain
/// opaque. A projection with normalized language tags lends its existing storage.
///
/// # Errors
/// Returns a diagnostic identifying the rejected projection term, or a storage failure.
pub fn dataset_from_gts_v2_snapshot(
    projection: &SnapshotProjection,
) -> Result<SnapshotDataset<'_>, RdfDiagnostic> {
    let source = projection.import();
    let mut resident = Resident;
    let mut memory = Memory::new(&mut resident);
    let mut losses = LossLedger::new();
    for (index, term) in source.terms().enumerate() {
        if let Err(mut diagnostic) = check_term(source, term, index, &mut losses, &mut memory) {
            diagnostic.location =
                Some(memory.boxed(RdfLocation::default().with_gts_term(index as u64))?);
            return Err(diagnostic);
        }
    }
    let (import, coalesced_quads) = if losses.entries().is_empty() {
        (OwnedOrBorrowed::Borrowed(source), 0)
    } else {
        let normalized = normalize_import(source, &mut memory)?;
        let quad_count = normalized
            .lines()
            .filter(|l| matches!(l, Line::Quad(..)))
            .count();
        (
            OwnedOrBorrowed::Owned(normalized),
            projection.quad_count() - quad_count,
        )
    };
    Ok(SnapshotDataset {
        import,
        losses,
        coalesced_quads,
    })
}

fn check_term(
    source: &RdfFold,
    term: &Term<'_>,
    index: usize,
    losses: &mut LossLedger,
    memory: &mut Memory<'_, Resident>,
) -> Result<(), RdfDiagnostic> {
    // IMPORT already enforces RDF positions, dependency order and reachability.
    match term {
        Term::Iri(iri) => validate_iri_with_memory(iri, memory)?,
        Term::Typed { datatype, .. } => {
            let Some(Term::Iri(iri)) = source.term(*datatype) else {
                return Err(RdfDiagnostic::error(
                    "gts-v2-snapshot-datatype",
                    "a projected datatype must resolve to an IRI",
                ));
            };
            if let Err(cause) = RdfLiteral::validate_components(iri, None, None) {
                return Err(cause.into_diagnostic_with_memory(memory)?);
            }
        }
        Term::Language {
            lexical,
            language,
            direction,
        } => {
            if let Err(cause) = langtag::parse(language) {
                return Err(LiteralComponentError::LanguageTag(cause)
                    .into_diagnostic_with_memory(memory)?);
            }
            let direction = direction.map(|value| match value {
                LiteralDirection::LeftToRight => RdfTextDirection::Ltr,
                LiteralDirection::RightToLeft => RdfTextDirection::Rtl,
            });
            record_language_fold_loss(
                losses,
                lexical,
                (language, direction),
                FoldSite {
                    logical: "gts:v2-snapshot",
                    segment: None,
                    term: index as u64,
                },
                memory,
            )?;
        }
        Term::Blank { .. } | Term::Triple(_) => {}
        _ => return Err(unknown_term()),
    }
    Ok(())
}

fn unknown_term() -> RdfDiagnostic {
    RdfDiagnostic::error(
        "gts-v2-snapshot-term",
        "the projected term has no RDF term kind",
    )
}

fn normalize_import(
    source: &RdfFold,
    memory: &mut Memory<'_, Resident>,
) -> Result<RdfFold, RdfDiagnostic> {
    let mut normalized = RdfFold::default();
    let mut ids = Vec::new();
    memory.reserve(&mut ids, source.terms().len())?;
    for term in source.terms() {
        // Each dependency has already been remapped in this traversal.
        let remap = |id: TermId| ids[id.index()];
        let term = match term {
            Term::Iri(iri) => Term::Iri(Cow::Borrowed(iri)),
            Term::Blank { segment, label } => Term::Blank {
                segment: *segment,
                label: Cow::Borrowed(label),
            },
            Term::Typed { lexical, datatype } => Term::Typed {
                lexical: Cow::Borrowed(lexical),
                datatype: remap(*datatype),
            },
            Term::Language {
                lexical,
                language,
                direction,
            } => Term::Language {
                lexical: Cow::Borrowed(lexical),
                language: if langtag::is_identity_folded(language) {
                    Cow::Borrowed(language)
                } else {
                    Cow::Owned(langtag::identity_fold_with_memory(language, memory)?)
                },
                direction: *direction,
            },
            Term::Triple(parts) => Term::Triple(parts.map(remap)),
            _ => return Err(unknown_term()),
        };
        ids.push(normalized.intern_term(term).map_err(read_diagnostic)?);
    }
    let remap = |id: TermId| ids[id.index()];
    for line in source.lines() {
        let line = match line {
            Line::Quad(parts, graph) => Line::Quad(parts.map(remap), graph.map(remap)),
            Line::EmptyGraph(id) => Line::EmptyGraph(remap(id)),
            _ => {
                return Err(RdfDiagnostic::error(
                    "gts-v2-snapshot-line",
                    "a projected import contains a non-RDF line",
                ));
            }
        };
        normalized.add_line(line).map_err(read_diagnostic)?;
    }
    memory.release_vec(ids)?;
    Ok(normalized)
}
