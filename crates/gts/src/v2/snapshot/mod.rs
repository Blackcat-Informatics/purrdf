// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Bytewise state projections, signed assertions and bounded native snapshot publication.

mod catalog;
pub(super) use catalog::opener;
mod descriptor;
#[cfg(test)]
pub(in crate::v2) use descriptor::pages::witnesses;
#[cfg(test)]
pub(in crate::v2) use descriptor::{prefix_count, shapes};

pub use descriptor::pages::{
    CertifiedPages, PageFamily, PageFilter, PageKey, PageRecord, PageRequest,
};
#[cfg(test)]
pub(in crate::v2) use descriptor::query::Decision;
pub use descriptor::query::{
    DescriptorCore, DescriptorDecision, DescriptorEffect, DescriptorFinding, DescriptorInspection,
    DescriptorInvocation, DescriptorOutcome, DescriptorQuery, QueryClass,
};
pub use descriptor::{
    CatalogCertificate, CatalogProblem, DescriptorBlock, DescriptorDiscovery, DescriptorEntry,
    DescriptorLimits, DescriptorRef, DescriptorScope,
};
mod http;
pub mod native;
pub(in crate::v2) use catalog::{LOCATOR_POSITION, ObservedClose, linked_payload};
pub use http::{
    HttpContentRange, HttpObject, HttpRangeRequest, HttpRangeResponse, HttpRead, HttpReply,
    HttpSnapshot,
};
mod object;
pub use object::{
    DeclaredSnapshot, ObjectRead, SnapshotMember, SnapshotOccurrence, SnapshotStorage,
};
pub use transport::SnapshotRangeInput;
pub(super) mod transport;
mod writer;
pub use catalog::{
    BootstrapRead, SnapshotBinding, SnapshotCatalog, SnapshotSelection, SnapshotSelector,
};
pub use transport::{
    SnapshotBlock, SnapshotBounds, SnapshotError, SnapshotLocation, SnapshotRead, SnapshotReader,
    SnapshotRole, SnapshotTraffic, VerifiedBlockLocation,
};
pub use writer::{SnapshotOffer, SnapshotWriter};

mod authority;
mod freshness;
mod private;
mod recipient;
mod statement;
mod trust;

pub(super) use authority::MAX_AUTHORITY_FRAME;
pub use authority::{AuthorityFrame, AuthorityProof, AuthorityRejection};
pub use freshness::{CheckpointGrant, Freshness, check_freshness};
pub use private::{RecipientGrant, RecipientSession};
pub use recipient::{RecipientScope, RecipientVisibility, may_disclose_to};
pub use statement::{PublicCheckpoint, SnapshotAssertion, authority_statement_issuer};
pub use trust::{
    AcceptedSnapshot, CertifiedDerivation, Derivation, DerivationEvidence, DerivationGrant,
    DerivationScope, ManifestIntegrity, NativeReconstruction, SelectedSnapshot, check_derivation,
};

#[cfg(test)]
pub(in crate::v2) mod authority_tests;

use core::fmt;
use std::io;

use purrdf_core::canonical_labelling::{LabellingCapacity, Limit, ViewError};

use super::canonical::{BlankSource, label_constructed_rdf};
use super::{FoldError, Line, RdfFold, RdfGraph, ReadError, ReferenceFold, Term, TermId};
use crate::FastMap;

/// The set of folded lines selected under P3 §10a.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProjectionVariant {
    /// Apply the named state's resolved suppressions.
    Visible,
    /// Include every folded line through the naming commit.
    Whole,
}

impl ProjectionVariant {
    const fn from_code(code: u64) -> Option<Self> {
        match code {
            1 => Some(Self::Visible),
            2 => Some(Self::Whole),
            _ => None,
        }
    }

    const fn code(self) -> u8 {
        match self {
            Self::Visible => 1,
            Self::Whole => 2,
        }
    }
}

/// Distinctions in a source state that its bytewise RDF projection erases.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ProjectionLoss {
    /// Folded lines suppressed by this variant.
    pub hidden_lines_omitted: usize,
    /// Selected reifier bindings converted to ordinary quads.
    pub reifier_lines: usize,
    /// Selected annotation lines converted to ordinary quads.
    pub annotation_lines: usize,
    /// Sum of the counts delivered on the selected lines under P3-31.
    pub annotation_multiplicity: u128,
    /// Additional candidate quads that coincide with another selected quad.
    pub coincident_rows: usize,
    /// Distinct VALUES pairs in the source.
    pub typed_value_pairs: usize,
    /// Distinct bindings in the source.
    pub bindings: usize,
    /// Distinct suppression entries in the source.
    pub suppressions: usize,
    /// Distinct names in the source blob set.
    pub blob_entries: usize,
}

/// The admitted IMPORT of a selected state's bytewise RDF projection.
#[derive(Debug)]
pub struct SnapshotProjection {
    state: [u8; 32],
    variant: ProjectionVariant,
    import: RdfFold,
    quads: usize,
    digest: [u8; 32],
    blanks: FastMap<TermId, u64>,
    loss: ProjectionLoss,
}

impl SnapshotProjection {
    /// Commit whose run supplied this projection.
    #[must_use]
    pub const fn state(&self) -> &[u8; 32] {
        &self.state
    }

    /// Selection applied before projecting lines to quads.
    #[must_use]
    pub const fn variant(&self) -> ProjectionVariant {
        self.variant
    }

    /// Quads, explicit empty graph names and their reachable terms.
    #[must_use]
    pub const fn import(&self) -> &RdfFold {
        &self.import
    }

    /// Number of distinct quads before RDF language-tag normalization.
    #[must_use]
    pub const fn quad_count(&self) -> usize {
        self.quads
    }

    /// P3 content digest of the labelled IMPORT.
    #[must_use]
    pub const fn dataset_digest(&self) -> &[u8; 32] {
        &self.digest
    }

    /// Canonical position of a blank handle in this import.
    #[must_use]
    pub fn blank_position(&self, id: TermId) -> Option<u64> {
        self.blanks.get(&id).copied()
    }

    /// Counts obtained from the selected state.
    #[must_use]
    pub const fn loss(&self) -> &ProjectionLoss {
        &self.loss
    }
}

/// Failure to select a complete source or construct and label its import.
#[derive(Debug)]
#[non_exhaustive]
pub enum ProjectionError {
    /// The file registry check or replay of the named run failed.
    Read(ReadError),
    /// The read could not establish the state named by this selector.
    UnavailableState([u8; 32]),
    /// Building the imported fold failed.
    Fold(FoldError),
    /// The P3 labelling exceeded capacity or failed to lower the import.
    Labelling(ViewError<io::Error>),
}

impl fmt::Display for ProjectionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(e) => e.fmt(f),
            Self::UnavailableState(_) => f.write_str("the selected GTS state is unavailable"),
            Self::Fold(e) => e.fmt(f),
            Self::Labelling(e) => e.fmt(f),
        }
    }
}
purrdf_lex::error_source!(ProjectionError {
    Read,
    Fold,
    Labelling
});
thin_rust_error::variant_from!(ProjectionError { Read(ReadError), Fold(FoldError), Labelling(ViewError<io::Error>) });

impl thin_rust_error::StructuredError for ProjectionError {
    thin_rust_error::error_visit! {
        Read(cause) => "gts-v2-snapshot-source-read" { "cause" => Cause(cause) },
        UnavailableState(state) => "gts-v2-snapshot-state-unavailable" { "state" => Bytes(state) },
        Fold(cause) => "gts-v2-snapshot-import" { "cause" => Cause(cause) },
        Labelling(cause) => "gts-v2-snapshot-labelling" { "cause" => Cause(cause) },
    }
}

impl RdfGraph<'_> {
    /// Construct the bytewise projection of the run through the selected commit.
    ///
    /// Every observed segment must declare registry 3, including segments after
    /// the selected commit. Check this before replay or charging the import's
    /// labelled weight to the caller's shared account.
    ///
    /// # Errors
    /// Returns the registry, replay, admission, storage or labelling failure.
    #[expect(
        clippy::result_large_err,
        reason = "preserve the native read cause without allocating on failure"
    )]
    pub fn snapshot_projection(
        &self,
        state: [u8; 32],
        variant: ProjectionVariant,
        limit: Limit,
        capacity: &mut LabellingCapacity<'_>,
    ) -> Result<SnapshotProjection, ProjectionError> {
        self.require_current_registry()?;
        let selected = self
            .read_state(&state)?
            .ok_or(ProjectionError::UnavailableState(state))?;
        let (import, quads, loss) = project(
            selected.rdf,
            &selected.references,
            selected.blob_set.len(),
            variant,
        )?;
        let label = label_constructed_rdf(&import, BlankSource::SourceRun, limit, capacity)?;
        let blanks = label
            .positioned()
            .blank_positions(|segment, source| {
                import
                    .find_term(&Term::Blank {
                        segment,
                        label: source.into(),
                    })
                    .ok_or_else(|| {
                        io::Error::other("labelled blank is missing from its projected import")
                    })
            })
            .map_err(ViewError::Read)?;
        Ok(SnapshotProjection {
            state,
            variant,
            import,
            quads,
            digest: label
                .content_digest
                .expect("the projected import holds only resolved lines"),
            blanks,
            loss,
        })
    }
}

pub(in crate::v2) fn project(
    mut rdf: RdfFold,
    references: &ReferenceFold,
    blob_entries: usize,
    variant: ProjectionVariant,
) -> Result<(RdfFold, usize, ProjectionLoss), FoldError> {
    let mut loss = ProjectionLoss {
        typed_value_pairs: rdf.values().len(),
        bindings: references.bindings.len(),
        suppressions: references.suppressions.len(),
        blob_entries,
        ..ProjectionLoss::default()
    };
    let visible =
        |line| variant == ProjectionVariant::Whole || !references.visible.hides_line(line);
    let needs_reifies = rdf
        .lines()
        .any(|l| matches!(l, Line::ReifierBinding(..)) && visible(l));
    let reifies = needs_reifies
        .then(|| rdf.intern_term(Term::Iri(purrdf_iri::vocab::rdf::REIFIES.into())))
        .transpose()?;
    let (terms, mut lines) = rdf.into_projection_parts();
    let mut ids = Vec::new();
    ids.try_reserve_exact(terms.terms().len())?;
    ids.resize(terms.terms().len(), None);
    lines.retain_mut(|line| {
        if !visible(*line) {
            loss.hidden_lines_omitted += 1;
            return false;
        }
        let mut mark = |id: TermId| ids[id.index()] = Some(id);
        let (parts, graph) = match *line {
            Line::Quad(parts, graph) => (parts, graph),
            Line::Annotation(parts, count, graph) => {
                loss.annotation_lines += 1;
                loss.annotation_multiplicity += u128::from(count.get());
                (parts, graph)
            }
            Line::ReifierBinding([r, t], graph) => {
                loss.reifier_lines += 1;
                (
                    [
                        r,
                        reifies.expect("selected reifier requires its predicate"),
                        t,
                    ],
                    graph,
                )
            }
            Line::EmptyGraph(id) => {
                mark(id);
                return true;
            }
        };
        parts.into_iter().chain(graph).for_each(mark);
        *line = Line::Quad(parts, graph);
        true
    });
    for (index, term) in terms.terms().enumerate().rev() {
        if ids[index].is_none() {
            continue;
        }
        match term {
            Term::Typed { datatype, .. } => ids[datatype.index()] = Some(*datatype),
            Term::Triple(parts) => {
                for id in parts {
                    ids[id.index()] = Some(*id);
                }
            }
            _ => {}
        }
    }
    let mut import = RdfFold::default();
    for (index, mut term) in terms.into_terms().enumerate() {
        if ids[index].is_none() {
            continue;
        }
        let remap =
            |id: TermId| ids[id.index()].expect("a reachable term marks all earlier dependencies");
        match &mut term {
            Term::Typed { datatype, .. } => *datatype = remap(*datatype),
            Term::Triple(parts) => *parts = parts.map(remap),
            _ => {}
        }
        ids[index] = Some(import.intern_term(term)?);
    }
    let mut quads = 0;
    for line in lines {
        let remap = |id: TermId| ids[id.index()].expect("selected line terms are imported");
        let line = match line {
            Line::Quad(parts, graph) => Line::Quad(parts.map(remap), graph.map(remap)),
            Line::EmptyGraph(id) => Line::EmptyGraph(remap(id)),
            _ => unreachable!("projection produces only quads and empty graphs"),
        };
        if import.contains_line(line) {
            loss.coincident_rows += 1;
        } else {
            import.add_line(line)?;
            quads += usize::from(matches!(line, Line::Quad(..)));
        }
    }
    Ok((import, quads, loss))
}
