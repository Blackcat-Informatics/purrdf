// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Local certification of an immutable public shard set for byte-buffer hosts.

mod receipt;

use core::cell::Cell;
use std::io;

use purrdf_core::FastMap;
use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};
use purrdf_gts::v2::snapshot::native::{NativeShardSet, ShardMember, ShardSetIdentity};
use purrdf_gts::v2::snapshot::{
    BootstrapRead, CertifiedPages, PageFamily, ProjectionVariant, SnapshotBounds, SnapshotError,
    SnapshotProjection, SnapshotRangeInput, SnapshotReader, SnapshotSelection, SnapshotSelector,
    SnapshotTraffic,
};
use purrdf_gts::v2::{ReadGraph, ReadLimits, read_with_limits};
use purrdf_hash::error::NativeError;
use purrdf_lex::allocation::Shared;

use super::{
    ShardDatasetView, ShardPageMode, ShardQueryError, ShardQueryLimits, ShardScans,
    StrictShardProjection,
};
use crate::gts::generation_two::{GtsV2DatasetError, read_diagnostic};

/// An immutable public publication and its independently authorized source.
/// Supply the publication commit and source state from outside these files.
pub struct ShardFile {
    /// P5 publication commit.
    pub publication: [u8; 32],
    /// Named commit in the source file.
    pub state: [u8; 32],
    /// Complete P10 publication, including its locator.
    pub bytes: Vec<u8>,
    /// Original generation 2 source bytes for the selected state.
    pub source: Vec<u8>,
}

purrdf_hash::debug_non_exhaustive!(ShardFile {});

/// A public snapshot with a locally reconstructed or authenticated strict
/// RDF certificate. No source folds survive certification. Reopened sets
/// use [Self::view_with_members] for access to member bytes.
pub struct ShardArchive {
    set: NativeShardSet,
    selection: SnapshotSelection,
    proof: StrictShardProjection,
    pages: Vec<CertifiedPages>,
    bytes: Vec<u8>,
    members: FastMap<[u8; 32], Vec<u8>>,
    traffic: SnapshotTraffic,
}

purrdf_hash::debug_non_exhaustive!(ShardArchive {});

fn source_error(cause: impl NativeError + 'static) -> ShardQueryError {
    Shared::try_new(read_diagnostic(cause))
        .map_or(ShardQueryError::Allocation, ShardQueryError::Rdf)
}

fn graph(
    bytes: &[u8],
    limits: ReadLimits,
) -> Result<purrdf_gts::v2::RdfGraph<'_>, ShardQueryError> {
    let ReadGraph::Second(graph) = read_with_limits(bytes, limits).map_err(source_error)? else {
        return Err(source_error(GtsV2DatasetError::FirstGeneration));
    };
    Ok(graph)
}

impl ShardFile {
    fn project(
        &self,
        variant: ProjectionVariant,
        limits: ReadLimits,
        capacity: &mut LabellingCapacity<'_>,
    ) -> Result<SnapshotProjection, ShardQueryError> {
        // A valid locator authenticates the selected close only. Check the
        // complete publication before retaining any of its immutable bytes.
        graph(&self.bytes, limits)?
            .into_complete_rdf()
            .map_err(source_error)?;
        let source = graph(&self.source, limits)?;
        let projection = source
            .snapshot_projection(self.state, variant, Limit::ENGINE, capacity)
            .map_err(source_error)?;
        source.into_complete_rdf().map_err(source_error)?;
        Ok(projection)
    }
}

fn ranges(bytes: &[u8]) -> (u64, impl SnapshotRangeInput + Send + '_) {
    (bytes.len() as u64, move |start: u64, target: &mut [u8]| {
        let part = usize::try_from(start)
            .ok()
            .and_then(|at| bytes.get(at..))
            .and_then(|tail| tail.get(..target.len()))
            .ok_or(io::ErrorKind::UnexpectedEof)?;
        target.copy_from_slice(part);
        Ok(Some(part.len()))
    })
}

impl ShardArchive {
    /// Verify the named state, set and member publications, global partition,
    /// blank mappings and requested page families before admitting RDF.
    /// The caller authorizes the public history and every source state.
    /// This comparison establishes derivation, without a freshness claim.
    /// Read limits apply to each whole file. The projection labelling account
    /// and physical snapshot budget each cover the set and all members together.
    /// Multiple states may share one publication. Supply identical publication
    /// bytes with each state and one source per distinct selection.
    ///
    /// # Errors
    /// Returns the source or publication failure, a selection error for duplicate
    /// or unused inputs, a missing member or descriptor, a derivation mismatch,
    /// a strict RDF refusal or a capacity failure.
    pub fn certify(
        history: [u8; 32],
        variant: ProjectionVariant,
        publication: ShardFile,
        members: Vec<ShardFile>,
        families: &[PageFamily],
        limits: ReadLimits,
        transport: SnapshotBounds,
    ) -> Result<Self, ShardQueryError> {
        let labels = limits.labelling.unwrap_or_default();
        let mut capacity = LabellingCapacity::new(labels.lines_per_fold, labels.bytes_per_read)
            .with_credit(limits.work.labelling_units, None);
        let source = publication.project(variant, limits, &mut capacity)?;
        let (size, input) = ranges(&publication.bytes);
        let mut reader = SnapshotReader::new(size, transport, input);
        let catalog = reader.open(BootstrapRead::Exact, Some(publication.publication))?;
        let selector = SnapshotSelector::State(variant, publication.state);
        let selection = reader
            .select(&catalog, Some(selector))?
            .ok_or(ShardQueryError::Selection)?;
        let set = NativeShardSet::open(&selection, history)?;
        let mut files = FastMap::default();
        let mut projections = FastMap::default();
        files
            .try_reserve(members.len())
            .map_err(SnapshotError::from)?;
        projections
            .try_reserve(members.len())
            .map_err(SnapshotError::from)?;
        for member in members {
            let pin = (member.publication, member.state);
            if projections.contains_key(&pin) {
                return Err(ShardQueryError::Selection);
            }
            // P10 resolves a transport by publication alone. State selects
            // the projection within that one immutable representation.
            let prior = files.get(&member.publication);
            if prior.is_some_and(|bytes| bytes != &member.bytes)
                || (member.publication == publication.publication
                    && member.bytes != publication.bytes)
            {
                return Err(ShardQueryError::Selection);
            }
            let projection = member.project(variant, limits, &mut capacity)?;
            files.entry(member.publication).or_insert(member.bytes);
            projections.insert(pin, (projection, Cell::new(false)));
        }
        let trust = set
            .reconstruct(&mut reader, &source, |member| {
                let pin = (member.publication, member.state);
                let Some((local, used)) = projections.get(&pin) else {
                    return Ok(None);
                };
                let bytes = files
                    .get(&member.publication)
                    .ok_or(SnapshotError::Selector)?;
                used.set(true);
                let (size, input) = ranges(bytes);
                Ok(Some((size, input, local)))
            })?
            .ok_or(ShardQueryError::Selection)?;
        if projections.values().any(|(_, used)| !used.get()) {
            return Err(ShardQueryError::Selection);
        }
        drop(projections);
        let proof = StrictShardProjection::certify(&set, trust, &source, &mut reader)?;
        let mut pages = Vec::<CertifiedPages>::new();
        pages
            .try_reserve_exact(families.len())
            .map_err(SnapshotError::from)?;
        for &family in families {
            if pages.iter().any(|p| p.family().codes() == family.codes()) {
                return Err(ShardQueryError::Selection);
            }
            pages.push(
                selection
                    .certify_pages(&mut reader, &source, family)?
                    .ok_or(ShardQueryError::Selection)?,
            );
        }
        let traffic = reader.traffic();
        drop(reader);
        Ok(Self {
            set,
            selection,
            proof,
            pages,
            bytes: publication.bytes,
            members: files,
            traffic,
        })
    }

    /// The authenticated set identity, scoped to the caller's public history.
    #[must_use]
    pub const fn identity(&self) -> ShardSetIdentity {
        self.set.identity()
    }

    /// Range work during local certification, excluding whole-file admission.
    #[must_use]
    pub const fn certification_traffic(&self) -> SnapshotTraffic {
        self.traffic
    }

    /// Free a member's publication bytes for the lifetime of this archive.
    /// All states sharing that publication become unavailable to [`Self::view`].
    /// The set's certificate remains valid for [`Self::view_with_members`].
    /// Return false for an unknown or already released publication.
    pub fn release_member(&mut self, publication: &[u8; 32]) -> bool {
        self.members.remove(publication).is_some()
    }

    /// Start one SPARQL operation with fresh transport and workspace limits.
    /// Pass no page mode to use core scans alone.
    ///
    /// # Errors
    /// Returns an allocation failure or a refusal to prepare descriptor access.
    pub fn view<'a>(
        &'a self,
        limits: ShardQueryLimits,
        mode: Option<ShardPageMode<'a>>,
    ) -> Result<impl ShardScans + Sync + 'a, ShardQueryError> {
        self.view_with_members(limits, mode, move |m| {
            Ok(self.members.get(&m.publication).map(|bytes| ranges(bytes)))
        })
    }

    /// Start an operation using the certified set and caller-supplied members.
    /// Authorize each requested publication and return its immutable extent
    /// and input, or `Ok(None)` for an unavailable member. The resolver replaces
    /// all resident member access. Set and member reads share the operation budget.
    ///
    /// # Errors
    /// Returns an allocation failure or a refusal to prepare descriptor access.
    /// Resolver errors surface when a scan reaches the member.
    pub fn view_with_members<'a, T: SnapshotRangeInput + 'a>(
        &'a self,
        limits: ShardQueryLimits,
        mode: Option<ShardPageMode<'a>>,
        resolve: impl FnMut(&ShardMember) -> Result<Option<(u64, T)>, SnapshotError> + 'a,
    ) -> Result<impl ShardScans + 'a, ShardQueryError> {
        let view =
            ShardDatasetView::new(&self.set, &self.proof, ranges(&self.bytes), resolve, limits)?;
        if let Some(mode) = mode {
            view.with_query_pages(&self.selection, &self.pages, mode)
        } else {
            Ok(view)
        }
    }
}
