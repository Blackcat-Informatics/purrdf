// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Visible blob bindings and their verified bodies from one immutable file.

use core::ops::ControlFlow;
use std::collections::TryReserveError;

use super::{
    BodyLocation, Digest, InitialReadEvidence, ReadError, ReadFailure, ReadGraph, ReadLimits,
    SelectionCapture, SignatureInputs, SubstringCoverage, SubstringPlan, SubstringTarget,
    SubstringVisit, WholeSubstringRead, read_with_observations, visit_matches,
};
use crate::FastMap;
use crate::v2::read::binding_query::{BindingQuery, BindingSelection};
use crate::v2::read::definition_query::{DefinitionEvidence, DefinitionQuery, DefinitionSelection};
use crate::v2::read::statement_query::StatementEvidence;
use crate::v2::{
    RdfFold, ReferenceFold, Referent, ResolvedLeaf, SourceIndexRead, StatementMatches,
    StatementPattern, StatementQuery, TermId, Visibility, sealing::SealingInputs,
};

/// Availability of a named blob in the visible file fold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachmentStatus {
    /// No visible declaration resolves the binding.
    Undeclared,
    /// A visible declaration supplies no verified body in this read.
    Unavailable,
    /// The exact bytes are available, including any recipe reconstruction.
    Verified,
}

#[derive(Default)]
struct Declaration {
    body: Option<usize>,
    occurrence: Option<SubstringTarget>,
}

/// Complete visible file lines, bindings and searchable blob declarations.
///
/// The read includes readable uncommitted content. It does not select a
/// historical commit or establish the authority of the file's publisher.
pub struct AttachmentRead<'a> {
    rdf: RdfFold,
    references: ReferenceFold,
    declarations: FastMap<Digest, Declaration>,
    search: WholeSubstringRead<'a>,
    statements: Option<StatementEvidence<'a>>,
    definitions: Option<DefinitionEvidence>,
    unauthenticated_suppress: u64,
}

purrdf_hash::debug_non_exhaustive!(['a] AttachmentRead<'a> { unauthenticated_suppress });

impl<'a> AttachmentRead<'a> {
    /// Resolve the file and capture the clear indexes for this audience in one read.
    /// The caller authenticates the audience and supplies any recipient keys.
    /// A first-generation input returns `None`.
    ///
    /// # Errors
    /// Returns a read, completeness, registry, visibility or allocation failure.
    #[expect(clippy::result_large_err, reason = "preserve the native read failure")]
    pub fn read(
        bytes: &'a [u8],
        limits: ReadLimits,
        signatures: &SignatureInputs<'_>,
        sealing: Option<&'a SealingInputs>,
        audience: &'a [u8],
    ) -> Result<Option<Self>, ReadError> {
        Self::capture(
            bytes,
            limits,
            signatures,
            sealing,
            audience,
            SelectionCapture::Substrings,
        )
    }

    /// Read visible attachments, physical statement rows, dictionary definitions
    /// and all six source index families from the same immutable image, recipient
    /// inputs and caller-authenticated audience. Generation one returns `None`.
    ///
    /// # Errors
    /// Returns a read, registry, visibility or evidence allocation failure.
    #[expect(clippy::result_large_err, reason = "preserve the native read failure")]
    pub fn read_indexed(
        bytes: &'a [u8],
        limits: ReadLimits,
        signatures: &SignatureInputs<'_>,
        sealing: Option<&'a SealingInputs>,
        audience: &'a [u8],
    ) -> Result<Option<Self>, ReadError> {
        Self::capture(
            bytes,
            limits,
            signatures,
            sealing,
            audience,
            SelectionCapture::FoldQuery,
        )
    }

    #[expect(clippy::result_large_err, reason = "preserve the native read failure")]
    fn capture(
        bytes: &'a [u8],
        limits: ReadLimits,
        signatures: &SignatureInputs<'_>,
        sealing: Option<&'a SealingInputs>,
        audience: &'a [u8],
        selection: SelectionCapture,
    ) -> Result<Option<Self>, ReadError> {
        let capture = InitialReadEvidence {
            selection,
            ..InitialReadEvidence::default()
        };
        let ReadGraph::Second(graph) =
            read_with_observations(bytes, limits, signatures, sealing, capture)?
        else {
            return Ok(None);
        };
        let mut graph = graph.require_materialized()?;
        graph.require_current_registry()?;
        let Visibility::Complete {
            unauthenticated_suppress,
        } = graph.visibility
        else {
            return Err(ReadError {
                offset: 0,
                failure: ReadFailure::OmittedContent,
            });
        };
        let statements = matches!(selection, SelectionCapture::FoldQuery)
            .then(|| StatementEvidence::take(&mut graph, limits, audience))
            .transpose()?;
        let definitions = graph
            .definition_frames
            .take()
            .map(|capture| capture.evidence);
        graph.retain_visible_rdf();
        let visible = &graph.references.visible;
        let mut declarations = FastMap::default();
        declarations
            .try_reserve(graph.blob_set.len())
            .map_err(|error| ReadError {
                offset: 0,
                failure: ReadFailure::from(error),
            })?;
        for entry in &graph.blob_set {
            if !visible.hides_blob(&entry.name.digest) {
                declarations.insert(entry.name.digest, Declaration::default());
            }
        }
        for (index, blob) in graph.blobs.iter().enumerate() {
            if let Some(declaration) = declarations.get_mut(&blob.name.digest) {
                declaration.body.get_or_insert(index);
            }
        }
        let captured = graph.substrings.ok_or(ReadError {
            offset: 0,
            failure: ReadFailure::MissingContent,
        })?;
        // An index for a chunk cannot exclude a match across recipe boundaries.
        // Bind a filter only to the very same full blob occurrence we search.
        for row in &captured.occurrences {
            if let BodyLocation::Blob(index) = row.body
                && let Some(declaration) = declarations.get_mut(&row.target.name.digest)
                && declaration.body == Some(index)
                && graph.blobs[index].name == row.target.name
            {
                declaration.occurrence = Some(row.target);
            }
        }
        Ok(Some(Self {
            rdf: graph.rdf,
            references: graph.references,
            declarations,
            statements,
            definitions,
            search: WholeSubstringRead {
                audience,
                item_limit: limits.second_generation.items,
                literal_limit: limits.second_generation.payload.decoded_bytes_per_frame,
                occurrences: captured.occurrences,
                blobs: graph.blobs,
                retained_units: captured.retained_units,
            },
            unauthenticated_suppress,
        }))
    }

    /// Borrow the source directory retained by [`Self::read_indexed`].
    /// Source postings may refer to hidden rows. Check visibility separately.
    #[must_use]
    pub fn source_indexes(&self) -> Option<&SourceIndexRead<'a>> {
        self.statements.as_ref().map(|rows| &rows.sources)
    }

    /// Join visible physical statements by reifier over this file. Both
    /// limits apply per posting probe. Zero payload credit forces a scan.
    /// The returned term handles belong to [`Self::rdf`].
    ///
    /// # Errors
    /// Returns missing content without [`Self::read_indexed`], or the
    /// underlying probe or storage failure.
    #[expect(clippy::result_large_err, reason = "preserve the native read failure")]
    pub fn select_statements(
        &self,
        operands: &RdfFold,
        pattern: StatementPattern,
        payload_limit: u64,
        location_limit: u64,
    ) -> Result<StatementMatches<'_>, ReadError> {
        let statements = self.statements.as_ref().ok_or(ReadError {
            offset: 0,
            failure: ReadFailure::MissingContent,
        })?;
        statements.select(
            &self.rdf,
            StatementQuery {
                operands,
                pattern,
                include_hidden: false,
                payload_limit,
                location_limit,
            },
        )
    }

    /// Select physical dictionary definitions or stored values across the file.
    /// A matching definition does not establish a visible line or binding.
    /// Each signed restriction applies only to its family and clear interval.
    /// Zero payload credit forces an exhaustive scan.
    ///
    /// # Errors
    /// Returns missing content without [`Self::read_indexed`], an invalid
    /// value range for malformed endpoints, or a probe or allocation failure.
    /// Unreadable slots supply no term.
    #[expect(clippy::result_large_err, reason = "preserve the native read failure")]
    pub fn select_definitions(
        &self,
        query: DefinitionQuery<'_>,
        payload_limit: u64,
        location_limit: u64,
    ) -> Result<DefinitionSelection, ReadError> {
        let (Some(definitions), Some(sources)) = (&self.definitions, self.source_indexes()) else {
            return Err(ReadError {
                offset: 0,
                failure: ReadFailure::MissingContent,
            });
        };
        definitions.select(&self.rdf, sources, query, payload_limit, location_limit)
    }

    /// File terms with the visible RDF lines. Binding handles use this same arena.
    #[must_use]
    pub const fn rdf(&self) -> &RdfFold {
        &self.rdf
    }

    /// Number of applied suppression frames without authentication.
    #[must_use]
    pub const fn unauthenticated_suppress(&self) -> u64 {
        self.unauthenticated_suppress
    }

    /// Distinct visible blob bindings in file order. An unnamed ground leaf
    /// has no term handle. Suppressing a declaration leaves its bindings intact.
    pub fn bindings(&self) -> impl Iterator<Item = (Option<TermId>, Digest)> + '_ {
        self.references
            .bindings
            .iter()
            .enumerate()
            .filter_map(|(index, binding)| {
                let Referent::Blob(digest) = binding.referent else {
                    return None;
                };
                if self.references.visible.hides_binding(index) {
                    return None;
                }
                let term = match &binding.term {
                    ResolvedLeaf::Named(term) => Some(*term),
                    ResolvedLeaf::Ground(_) => None,
                };
                Some((term, digest))
            })
    }

    /// Select visible bindings for one exact blob referent in file order.
    /// A missing index, absent trust or exceeded probe limit keeps the full
    /// interval. Report an exact blob suppression even if no declaration
    /// matches it. Declaration visibility does not remove a binding.
    ///
    /// # Errors
    /// Returns a native allocation failure or inconsistent origin evidence.
    #[expect(clippy::result_large_err, reason = "preserve the native read failure")]
    pub fn select_bindings(&self, query: BindingQuery) -> Result<BindingSelection, ReadError> {
        BindingSelection::select(&self.rdf, &self.references, self.source_indexes(), query)
    }

    /// Resolve the name against visible declarations alone.
    #[must_use]
    pub fn status(&self, digest: &Digest) -> AttachmentStatus {
        match self.declarations.get(digest) {
            None => AttachmentStatus::Undeclared,
            Some(entry) if entry.body.is_some() => AttachmentStatus::Verified,
            Some(_) => AttachmentStatus::Unavailable,
        }
    }

    /// Match literal octets, including overlaps. Pass zero probe credit for an
    /// exhaustive scan. Return the original occurrence plan where available.
    /// A missing body yields incomplete coverage. A visitor stop yields no verdict.
    ///
    /// # Errors
    /// Returns a refusal to allocate the exact matcher's prefix table.
    pub fn search_visiting<B>(
        &self,
        digest: &Digest,
        literal: &[u8],
        probe_limit: u64,
        mut visit: impl FnMut(SubstringVisit) -> ControlFlow<B>,
    ) -> Result<ControlFlow<B, (SubstringCoverage, Option<SubstringPlan>)>, TryReserveError> {
        let Some(Declaration {
            body: Some(index),
            occurrence,
        }) = self.declarations.get(digest)
        else {
            return Ok(ControlFlow::Continue((SubstringCoverage::Incomplete, None)));
        };
        if let Some(target) = occurrence {
            return self
                .search
                .search_visiting(*target, self.search.audience, literal, probe_limit, visit)
                .map(|result| result.map_continue(|result| (result.coverage, Some(result.plan))));
        }
        let blob = &self.search.blobs[*index];
        let body_bytes = blob.name.length;
        if let ControlFlow::Break(reason) = visit(SubstringVisit::Body(body_bytes)) {
            return Ok(ControlFlow::Break(reason));
        }
        if let ControlFlow::Break(reason) = visit_matches(&blob.bytes, literal, |offset| {
            visit(SubstringVisit::Match(offset))
        })? {
            return Ok(ControlFlow::Break(reason));
        }
        Ok(ControlFlow::Continue((
            SubstringCoverage::Scanned { body_bytes },
            None,
        )))
    }
}
