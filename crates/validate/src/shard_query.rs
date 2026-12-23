// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Shared public P10 input and SPARQL contract for byte-buffer hosts.

mod evidence;
mod request;
pub use evidence::{ShardAnswer, ShardPlan, ShardResult};
pub use request::execute_shard_request;

use purrdf_core::{RdfDiagnostic, SparqlRequest};
use purrdf_gts::reader::{GtsReadLimitError, GtsReadLimits};
use purrdf_gts::v2::snapshot::{DescriptorLimits, PageFamily, ProjectionVariant, SnapshotBounds};
use purrdf_lex::allocation::{Memory, Resident, StorageError};
use purrdf_rdf::gts::{
    ShardArchive, ShardFile, ShardPageMode, ShardQueryEvidence, ShardQueryLimits, ShardScans,
    authenticated_gts_read_limits_v1,
};
use purrdf_sparql_eval::{
    CompleteSparqlResult, GovernedEvidence, GovernedFallibleOutcome, NativeSparqlEngine,
    QueryGovernors, QueryOptions,
};

/// Decode the descriptor kind, graph rank, predicate rank and parameter
/// for a P10 publication. Use zero for each unused field.
///
/// # Errors
/// Refuses unsupported kinds or parameter values. The writer or certifier
/// checks graph and predicate ranks in the selected dictionary.
pub fn query_page_family([kind, g, p, parameter]: [u64; 4]) -> Result<PageFamily, RdfDiagnostic> {
    Ok(match (kind, parameter) {
        (1, 0) if g == 0 && p == 0 => PageFamily::Labels,
        (2, 0) if g == 0 && p == 0 => PageFamily::Tokens,
        (3, n @ 1..=64) => PageFamily::Statistics(g, p, n),
        (5, 0) => PageFamily::Domains(g, p),
        (6, k @ 1..=4) => PageFamily::Values(g, p, k),
        (7, 0) => PageFamily::Paths(g, p),
        _ => {
            return Err(RdfDiagnostic::error(
                "gts-pages",
                "invalid P10 page kind or parameters",
            ));
        }
    })
}

fn request(query: &str) -> SparqlRequest<'_> {
    SparqlRequest {
        query,
        base_iri: None,
        substitutions: &[],
    }
}

fn refused(error: impl purrdf_hash::error::NativeError + 'static) -> RdfDiagnostic {
    crate::native_error::diagnostic("gts-shard-operation", error, None)
}

/// An independently reconstructed set for repeated SPARQL requests.
/// Each operation receives a fresh range account.
#[derive(Debug)]
pub struct ShardQueries {
    archive: ShardArchive,
    transport: SnapshotBounds,
    descriptors: DescriptorLimits,
    rows: usize,
    work: usize,
}

/// Bounded input files for one public set. Add the set first and its
/// members in any order. The input byte ceiling includes all sources.
#[derive(Debug)]
pub struct ShardInputs {
    set: Option<ShardFile>,
    members: Vec<ShardFile>,
    bytes: usize,
    limits: GtsReadLimits,
}

impl ShardInputs {
    /// Start an empty collection under the specified host limits.
    #[must_use]
    pub const fn new(limits: GtsReadLimits) -> Self {
        Self {
            set: None,
            members: Vec::new(),
            bytes: 0,
            limits,
        }
    }

    fn total(&self, bytes: usize, source: usize) -> Result<usize, RdfDiagnostic> {
        if bytes == 0 || source == 0 {
            return Err(RdfDiagnostic::error(
                "gts-shard-file",
                "supply both the publication and its source",
            ));
        }
        let total = self
            .bytes
            .checked_add(bytes)
            .and_then(|n| n.checked_add(source))
            .ok_or(StorageError::SizeOverflow)?;
        if total > self.limits.encoded_input_bytes {
            return Err(refused(GtsReadLimitError::input(total, self.limits)));
        }
        Ok(total)
    }

    /// Allocate both transfer buffers after checking the combined byte count.
    /// Fill them from the authorized immutable files before calling [Self::add].
    ///
    /// # Errors
    /// Returns a byte or allocation refusal before admitting a partial entry.
    pub fn allocate(
        &self,
        publication: [u8; 32],
        state: [u8; 32],
        bytes: usize,
        source: usize,
    ) -> Result<ShardFile, RdfDiagnostic> {
        self.total(bytes, source)?;
        let mut resident = Resident;
        let mut memory = Memory::new(&mut resident);
        let mut file = ShardFile {
            publication,
            state,
            bytes: Vec::new(),
            source: Vec::new(),
        };
        memory.reserve(&mut file.bytes, bytes)?;
        memory.reserve(&mut file.source, source)?;
        file.bytes.resize(bytes, 0);
        file.source.resize(source, 0);
        Ok(file)
    }

    /// Retain an immutable publication, original source and independent pins.
    ///
    /// # Errors
    /// Rejects missing bytes, an aggregate input overflow or a storage refusal.
    pub fn add(&mut self, file: ShardFile) -> Result<(), RdfDiagnostic> {
        let total = self.total(file.bytes.len(), file.source.len())?;
        if self.set.is_none() {
            self.set = Some(file);
        } else {
            Memory::new(&mut Resident).push(&mut self.members, file)?;
        }
        self.bytes = total;
        Ok(())
    }

    /// Open one public history with explicit publication and source pins.
    /// The caller authorizes the history, projection and all supplied files.
    /// The encoded limit covers all files together. Each whole read uses
    /// the item and decoded ceilings. Certification and each query separately
    /// bound requests by work, block count by items and transport bytes by
    /// the encoded and decoded ceilings. Metadata bounds catalog discovery.
    ///
    /// Supply zero or more groups of four integers in kind, graph, predicate,
    /// parameter order. Use global ranks. Graph zero selects the default graph.
    /// The parameter is the frequency limit for statistics, the value kind
    /// for ranges and zero for domains and paths.
    ///
    /// # Errors
    /// Returns a configuration, resource, file, projection or certification
    /// diagnostic. No query handle is available on failure.
    pub fn certify(
        self,
        history: [u8; 32],
        projection: &str,
        pages: &[u64],
    ) -> Result<ShardQueries, RdfDiagnostic> {
        let limits = self.limits;
        let set = self
            .set
            .ok_or_else(|| RdfDiagnostic::error("gts-shard-set", "supply the public set first"))?;
        let variant = variant(projection)?;
        let invalid = || {
            RdfDiagnostic::error(
                "gts-shard-pages",
                "expected distinct P10 query page kinds with graph, predicate and parameter",
            )
        };
        let (groups, tail) = pages.as_chunks::<4>();
        if !tail.is_empty() || groups.len() > 4 {
            return Err(invalid());
        }
        let mut families = Vec::new();
        families.try_reserve_exact(groups.len()).map_err(refused)?;
        for &group in groups {
            if group[0] < 3 {
                return Err(invalid());
            }
            families.push(query_page_family(group)?);
        }
        let transport = transport_bounds(limits);
        let mut read = authenticated_gts_read_limits_v1(limits);
        read.second_generation.payload.stored_bytes_per_frame = transport.per_encoded_frame;
        read.second_generation.payload.decoded_bytes_per_frame = transport.per_frame;
        read.work.labelling_units = limits.work as u64;
        read.work.cryptographic_units = limits.work as u64;
        let archive = ShardArchive::certify(
            history,
            variant,
            set,
            self.members,
            &families,
            read,
            transport,
        )
        .map_err(refused)?;
        Ok(ShardQueries::new(archive, limits, transport))
    }
}

fn variant(projection: &str) -> Result<ProjectionVariant, RdfDiagnostic> {
    Ok(match projection {
        "visible" => ProjectionVariant::Visible,
        "whole" => ProjectionVariant::Whole,
        _ => {
            return Err(RdfDiagnostic::error(
                "gts-shard-projection",
                "expected visible or whole",
            ));
        }
    })
}

fn transport_bounds(limits: GtsReadLimits) -> SnapshotBounds {
    SnapshotBounds {
        blocks: limits.items as u64,
        requests: limits.work as u64,
        physical: limits.encoded_input_bytes as u64,
        per_request: limits.encoded_frame_bytes as u64,
        range_output: limits.encoded_frame_bytes as u64,
        decoded: limits.total_decoded_bytes as u64,
        per_encoded_frame: limits.encoded_frame_bytes as u64,
        per_frame: limits.decoded_frame_bytes as u64,
    }
}

impl ShardQueries {
    fn new(archive: ShardArchive, limits: GtsReadLimits, transport: SnapshotBounds) -> Self {
        Self {
            archive,
            transport,
            descriptors: DescriptorLimits {
                primaries: limits.metadata_entries,
                matches: limits.metadata_entries,
            },
            rows: limits.rows,
            work: limits.work,
        }
    }

    /// Export the core strict reconstruction record for independent authentication.
    ///
    /// # Errors
    /// Refuses allocation or output beyond the encoded byte ceiling.
    pub fn receipt(&self) -> Result<Vec<u8>, RdfDiagnostic> {
        self.archive
            .receipt(
                usize::try_from(self.transport.physical).map_err(|_| StorageError::SizeOverflow)?,
            )
            .map_err(refused)
    }

    /// Free a member's bytes for this handle. Resident reads that need this
    /// publication lose coverage until the caller certifies a fresh handle.
    /// Return false when no such member remains.
    pub fn release_member(&mut self, publication: &[u8; 32]) -> bool {
        self.archive.release_member(publication)
    }

    /// Execute a prepared evidence query in core, accelerator or required mode.
    /// The workspace limits range caches. The input limits bound rows per
    /// bag and work for both consultations and candidate pairs.
    ///
    /// # Errors
    /// Returns an unsupported algebra, failed read or resource diagnostic.
    pub fn query_evidence<'a>(
        &self,
        plan: &'a ShardPlan,
        mode: &str,
        workspace: u64,
    ) -> Result<ShardAnswer<'a>, RdfDiagnostic> {
        let view = self.make_view(mode, workspace, ShardPageMode::FixedPlan)?;
        plan.evaluate(&view, self.evidence_limits())
    }

    fn evidence_limits(&self) -> purrdf_gts::v2::snapshot::native::compound::Limits {
        purrdf_gts::v2::snapshot::native::compound::Limits {
            rows: self.rows,
            scans: self.work,
            pairs: self.work,
        }
    }

    /// Execute a prepared evidence query with host reads for all members.
    /// The callback receives a publication pin, byte start and an admitted
    /// buffer. Authorize that immutable object on each call. Fill the entire
    /// buffer and report the exact length, or return `Ok(None)` for an
    /// unavailable range. The certified set and its proof stay local.
    ///
    /// # Errors
    /// Passes the diagnostic and any original callback exception to
    /// `diagnostic`. A wrong length or invalid block is a native failure.
    pub fn query_evidence_ranges<'a, E>(
        &self,
        plan: &'a ShardPlan,
        mode: &str,
        workspace: u64,
        read: impl Fn(&[u8; 32], u64, &mut [u8]) -> Result<Option<usize>, E>,
        diagnostic: impl FnOnce(RdfDiagnostic, Option<E>) -> E,
    ) -> Result<ShardAnswer<'a>, E> {
        let failure = core::cell::Cell::new(None);
        let execute = || {
            let (limits, pages) = self.settings(mode, workspace, ShardPageMode::FixedPlan)?;
            let view = self
                .archive
                .view_with_members(limits, pages, |member| {
                    let pin = member.publication;
                    let (read, failure) = (&read, &failure);
                    Ok(Some((
                        member.extent,
                        move |start: u64, target: &mut [u8]| {
                            read(&pin, start, target).map_err(|cause| {
                                failure.set(Some(cause));
                                std::io::Error::other("member range callback failed")
                            })
                        },
                    )))
                })
                .map_err(refused)?;
            plan.evaluate(&view, self.evidence_limits())
        };
        execute().map_err(|cause| diagnostic(cause, failure.take()))
    }

    /// Execute SPARQL with core scans, optional accelerators or required
    /// descriptors. The workspace ceiling is in bytes for this request.
    ///
    /// # Errors
    /// Returns an invalid mode, query diagnostic or typed operational failure.
    /// A late read failure discards all unpublished rows.
    pub fn query(
        &self,
        query: &str,
        mode: &str,
        workspace: u64,
    ) -> Result<CompleteSparqlResult<ShardQueryEvidence>, RdfDiagnostic> {
        let view = self.view(mode, workspace)?;
        NativeSparqlEngine::new()
            .query_fallible_view(&view, request(query), &QueryOptions::EMPTY)
            .map_err(refused)
    }

    /// Execute strict SPARQL with the same modes and range workspace as
    /// [Self::query]. Report evaluator consumption and shard traffic together.
    /// A resource trip returns an incomplete answer with the actual bound.
    ///
    /// # Errors
    /// Returns a diagnostic for a stop signal, invalid mode, query error
    /// or failed read. Missing coverage invalidates an unpublished answer.
    pub fn query_governed(
        &self,
        query: &str,
        mode: &str,
        workspace: u64,
        governors: &QueryGovernors,
    ) -> Result<GovernedFallibleOutcome<GovernedEvidence<ShardQueryEvidence>>, RdfDiagnostic> {
        let view = self.view(mode, workspace)?;
        NativeSparqlEngine::new()
            .query_governed_fallible_view(&view, request(query), &QueryOptions::EMPTY, governors)
            .map_err(refused)
    }

    fn view(
        &self,
        mode: &str,
        workspace: u64,
    ) -> Result<impl ShardScans + Sync + '_, RdfDiagnostic> {
        self.make_view(mode, workspace, ShardPageMode::Accelerator)
    }

    fn make_view(
        &self,
        mode: &str,
        workspace: u64,
        accelerator: ShardPageMode<'static>,
    ) -> Result<impl ShardScans + Sync + '_, RdfDiagnostic> {
        let (limits, pages) = self.settings(mode, workspace, accelerator)?;
        self.archive.view(limits, pages).map_err(refused)
    }

    fn settings(
        &self,
        mode: &str,
        workspace: u64,
        accelerator: ShardPageMode<'static>,
    ) -> Result<(ShardQueryLimits, Option<ShardPageMode<'static>>), RdfDiagnostic> {
        let pages = match mode {
            "core" => None,
            "accelerator" => Some(accelerator),
            "required" => Some(ShardPageMode::Required {
                limits: self.descriptors,
                certificate: None,
            }),
            _ => {
                return Err(RdfDiagnostic::error(
                    "gts-shard-mode",
                    "expected core, accelerator or required",
                ));
            }
        };
        let limits = ShardQueryLimits {
            transport: self.transport,
            rows: self.rows,
            workspace,
        };
        Ok((limits, pages))
    }
}
