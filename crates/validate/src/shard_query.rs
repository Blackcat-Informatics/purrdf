// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Shared public P10 input and SPARQL contract for byte-buffer hosts.

use purrdf_core::{RdfDiagnostic, SparqlRequest};
use purrdf_gts::reader::{GtsReadLimitError, GtsReadLimits};
use purrdf_gts::v2::snapshot::{DescriptorLimits, PageFamily, ProjectionVariant, SnapshotBounds};
use purrdf_lex::allocation::{Memory, Resident, StorageError};
use purrdf_rdf::gts::{
    ShardArchive, ShardFile, ShardPageMode, ShardQueryEvidence, ShardQueryLimits,
    authenticated_gts_read_limits_v1,
};
use purrdf_sparql_eval::{CompleteSparqlResult, NativeSparqlEngine, QueryOptions};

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
        let variant = match projection {
            "visible" => ProjectionVariant::Visible,
            "whole" => ProjectionVariant::Whole,
            _ => {
                return Err(RdfDiagnostic::error(
                    "gts-shard-projection",
                    "expected visible or whole",
                ));
            }
        };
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
        for &[kind, g, p, parameter] in groups {
            families.push(match (kind, parameter) {
                (3, n @ 1..=64) => PageFamily::Statistics(g, p, n),
                (5, 0) => PageFamily::Domains(g, p),
                (6, k @ 1..=4) => PageFamily::Values(g, p, k),
                (7, 0) => PageFamily::Paths(g, p),
                _ => return Err(invalid()),
            });
        }
        let transport = SnapshotBounds {
            blocks: limits.items as u64,
            requests: limits.work as u64,
            physical: limits.encoded_input_bytes as u64,
            per_request: limits.encoded_frame_bytes as u64,
            range_output: limits.encoded_frame_bytes as u64,
            decoded: limits.total_decoded_bytes as u64,
            per_encoded_frame: limits.encoded_frame_bytes as u64,
            per_frame: limits.decoded_frame_bytes as u64,
        };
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
        Ok(ShardQueries {
            archive,
            transport,
            descriptors: DescriptorLimits {
                primaries: limits.metadata_entries,
                matches: limits.metadata_entries,
            },
            rows: limits.rows,
        })
    }
}

impl ShardQueries {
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
        let pages = match mode {
            "core" => None,
            "accelerator" => Some(ShardPageMode::Accelerator),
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
        let view = self.archive.view(limits, pages).map_err(refused)?;
        NativeSparqlEngine::new()
            .query_fallible_view(
                &view,
                SparqlRequest {
                    query,
                    base_iri: None,
                    substitutions: &[],
                },
                &QueryOptions::EMPTY,
            )
            .map_err(refused)
    }
}
