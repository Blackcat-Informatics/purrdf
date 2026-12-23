// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! A strict RDF query session over a certified P10 public shard set.

mod account;
mod archive;
mod pages;
mod probes;
mod ranges;
mod terms;
pub use archive::{ShardArchive, ShardFile};
pub use terms::ShardTermGuard;

use core::{fmt, num::NonZeroU64};
use purrdf_gts::v2::snapshot::native::compound;
use std::sync::Mutex;

use purrdf_core::{
    DatasetView, FallibleDatasetView, GraphMatch, QuadIds, StatisticsStream, SubjectOrderedScan,
    ViewOperationStatus, ViewTermId, WorkspaceReservation,
};
use purrdf_gts::v2::Term;
use purrdf_gts::v2::snapshot::native::{
    CertifiedShardSet, MissingShard, NativeAnswer, NativeAnswerGrade, NativeGraphScope,
    NativePattern, NativeShardSet, NativeTermKey, QuadOrder, ShardMember, ShardSetIdentity,
};
use purrdf_gts::v2::snapshot::{
    SnapshotBounds, SnapshotError, SnapshotProjection, SnapshotRangeInput, SnapshotReader,
    SnapshotTraffic,
};
use purrdf_lex::allocation::{Memory, Resident, Shared, StorageError};

use super::dataset_from_gts_v2_snapshot;
use crate::{RdfDiagnostic, TermValue};
use account::{Account, Grant};
use pages::{AccessPlan, PageAccess, PageOutcome, PageProbe};
pub use pages::{ShardPageEvidence, ShardPageMode};
pub use probes::ShardScanEvidence;
use probes::{Active, Probes, Rows, SubjectCursor};
use ranges::{Cached, Sources};

/// A global P10 rank or a datatype IRI which exists only inside literals.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct ShardTermId(Id);
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
enum Id {
    Wire(NonZeroU64),
    Datatype(usize),
}
impl ViewTermId for ShardTermId {
    type JoinKeyAtom = u128;
    fn encode(self) -> u128 {
        match self.0 {
            Id::Wire(n) => u128::from(n.get()),
            Id::Datatype(n) => (1u128 << 64) | n as u128,
        }
    }
    purrdf_core::wide_computed_join_key_method!();
}

/// Selected artifact and transport/workspace evidence for one evaluator operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShardQueryEvidence {
    /// Publication, source state, variant, dataset, manifest and history.
    pub selection: ShardSetIdentity,
    /// Physical reads and native decoding since this view was opened.
    pub traffic: SnapshotTraffic,
    /// Descriptor probes, exclusions and findings for this operation.
    pub pages: ShardPageEvidence,
    /// Native scans, retained probe reuse and ordered subject cursors.
    pub scans: ShardScanEvidence,
    /// Current charge for caches, rows, term guards, retained missing-data evidence and evaluator reservations.
    pub live_bytes: u64,
    /// Highest simultaneous charged workspace. This excludes native decode buffers and
    /// per-scan block, translation and evidence scratch.
    pub peak_bytes: u64,
}

impl purrdf_hash::error::StructuredError for ShardQueryEvidence {
    purrdf_hash::error_visit! {
        @record self { selection, traffic, pages, scans, live_bytes, peak_bytes } => "gts-shard-query-evidence" {
            "audience" => Code("public"),
            "history" => Bytes(&self.selection.history),
            "publication" => Bytes(&self.selection.publication),
            "state" => Bytes(&self.selection.state),
            "projection" => Code(match self.selection.variant {
                purrdf_gts::v2::snapshot::ProjectionVariant::Visible => "visible",
                purrdf_gts::v2::snapshot::ProjectionVariant::Whole => "whole",
            }),
            "dataset" => Bytes(&self.selection.dataset),
            "manifest" => Bytes(&self.selection.manifest),
            "requests" => Unsigned(u128::from(self.traffic.requests)),
            "physical" => ByteCount(u128::from(self.traffic.physical)),
            "decoded" => ByteCount(u128::from(self.traffic.decoded)),
            "blocks" => Unsigned(u128::from(self.traffic.blocks)),
            "verified_frames" => Unsigned(u128::from(self.traffic.verified_frames)),
            "pages" => Record(&self.pages),
            "scans" => Record(&self.scans),
            "live_bytes" => ByteCount(u128::from(self.live_bytes)),
            "peak_bytes" => ByteCount(u128::from(self.peak_bytes)),
        }
    }
}

/// A typed refusal to admit or publish an RDF result.
#[non_exhaustive]
#[derive(Debug, Clone)]
pub enum ShardQueryError {
    /// Authentication of a previous complete reconstruction failed.
    Receipt(purrdf_core::SegmentedError),
    /// The certificate, source and requested publication disagree.
    Selection,
    /// A required descriptor lacks a supported coverage law or payload.
    UnsupportedDescriptor {
        /// First required claim that made this class unsupported.
        finding: purrdf_gts::v2::snapshot::DescriptorFinding,
        /// Other deciding extents withheld or over budget in the same probe.
        missing: Option<Shared<Vec<purrdf_gts::v2::snapshot::native::MissingSnapshotBlock>>>,
    },
    /// Strict RDF conversion refused a projected term.
    Rdf(Shared<RdfDiagnostic>),
    /// Normalization would change term identity or projected quad multiplicity.
    Normalization,
    /// A range, framing or authentication operation failed.
    Native(Shared<SnapshotError>),
    /// A compound query could not establish its scan or respect its limits.
    Compound(Shared<compound::Refusal>),
    /// Required member intervals or authenticated blocks could not be obtained.
    Incomplete(Shared<Vec<MissingShard>>),
    /// Required dictionary, graph or descriptor pages could not be obtained.
    Missing(Shared<Vec<purrdf_gts::v2::snapshot::native::MissingSnapshotBlock>>),
    /// A row, workspace or output limit was reached.
    Capacity,
    /// Storage allocation failed.
    Allocation,
    /// A callback unwound before the operation completed.
    Interrupted,
    /// An admitted storage operation failed.
    Storage(StorageError),
    /// An id does not belong to this view or its certified RDF domain.
    Term,
}

impl fmt::Display for ShardQueryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Receipt(e) => e.fmt(f),
            Self::Rdf(e) => e.fmt(f),
            Self::Native(e) => e.fmt(f),
            Self::Compound(e) => e.fmt(f),
            Self::Incomplete(v) => write!(f, "{} deciding shard interval(s) unavailable", v.len()),
            Self::Missing(v) => write!(f, "{} deciding snapshot block(s) unavailable", v.len()),
            Self::Capacity => f.write_str("snapshot query capacity exceeded"),
            Self::Allocation => f.write_str("snapshot query allocation failed"),
            Self::Normalization => {
                f.write_str("strict RDF conversion changes the selected bytewise snapshot")
            }
            Self::Selection => f.write_str("snapshot RDF proof and selection disagree"),
            Self::UnsupportedDescriptor { finding, .. } => write!(
                f,
                "unsupported required snapshot descriptor ({})",
                finding.code()
            ),
            Self::Storage(e) => e.fmt(f),
            Self::Interrupted => f.write_str("snapshot read interrupted by a panicking callback"),
            Self::Term => f.write_str("term outside the certified snapshot RDF domain"),
        }
    }
}
impl std::error::Error for ShardQueryError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Receipt(e) => Some(e),
            Self::Native(e) => Some(&**e),
            Self::Compound(e) => Some(&**e),
            Self::Rdf(e) => Some(&**e),
            Self::Storage(e) => Some(e),
            _ => None,
        }
    }
}
impl From<SnapshotError> for ShardQueryError {
    fn from(e: SnapshotError) -> Self {
        match e {
            SnapshotError::Storage(cause) => Self::Storage(cause),
            other => Shared::try_new(other).map_or(Self::Allocation, Self::Native),
        }
    }
}
purrdf_lex::variant_from!(ShardQueryError { Storage(StorageError), Receipt(purrdf_core::SegmentedError) });

impl purrdf_hash::error::StructuredError for ShardQueryError {
    purrdf_hash::error_visit! {
        Receipt(e) => "gts-shard-query-receipt" { "cause" => Cause(e) },
        Selection => "gts-shard-query-selection" {},
        UnsupportedDescriptor { finding, missing } => "gts-shard-query-unsupported-descriptor" {
            "finding" => Text(finding.code()),
            "entries" => List(missing.as_deref().map_or(&[][..], Vec::as_slice).iter().map(|e| purrdf_hash::error::ErrorValue::Record(e)))
        },
        Normalization => "gts-shard-query-normalization" {},
        Rdf(e) => "gts-shard-query-rdf" { "cause" => Cause(&**e) },
        Native(e) => "gts-shard-query-native" { "cause" => Cause(&**e) },
        Compound(e) => "gts-shard-query-compound" { "cause" => Cause(&**e) },
        Incomplete(m) => "gts-shard-query-incomplete" {
            "missing_intervals" => Unsigned(m.len() as u128),
            "entries" => List(m.iter().map(|e| purrdf_hash::error::ErrorValue::Record(e)))
        },
        Missing(m) => "gts-shard-query-missing" {
            "missing_blocks" => Unsigned(m.len() as u128),
            "entries" => List(m.iter().map(|e| purrdf_hash::error::ErrorValue::Record(e)))
        },
        Capacity => "gts-shard-query-capacity" {},
        Allocation => "gts-shard-query-allocation" {},
        Storage(e) => "gts-shard-query-storage" { "cause" => Cause(e) },
        Interrupted => "gts-shard-query-interrupted" {},
        Term => "gts-shard-query-term" {},
    }
}

fn complete<T>(
    answer: NativeAnswer<T>,
    account: Option<&Account>,
) -> Result<Vec<T>, ShardQueryError> {
    match answer.grade {
        NativeAnswerGrade::Exact | NativeAnswerGrade::Absent => Ok(answer.rows),
        NativeAnswerGrade::Incomplete if !answer.evidence.missing.is_empty() => {
            let entries = answer.evidence.missing;
            Err(match account {
                Some(account) => account.retain_missing(entries, ShardQueryError::Missing),
                None => Shared::try_new(entries)
                    .map_or(ShardQueryError::Allocation, ShardQueryError::Missing),
            })
        }
        NativeAnswerGrade::Incomplete => Err(ShardQueryError::Capacity),
        NativeAnswerGrade::UnsupportedOrder => Err(ShardQueryError::Term),
    }
}

/// Proof that the selected bytewise source is already a strict RDF fixed point.
/// The proof retains datatype identifiers and the binding, independently of the source fold.
#[derive(Debug)]
pub struct StrictShardProjection {
    trust: CertifiedShardSet,
    datatypes: Vec<(String, ShardTermId)>,
    blank_prefix: String,
    term_count: u64,
    triples: bool,
}

impl StrictShardProjection {
    /// Check the independently certified source under strict RDF admission, then bind
    /// each literal datatype to its wire rank or an auxiliary RDF-only identifier.
    ///
    /// # Errors
    /// Refuses divergent selections, RDF conversion losses, unavailable datatype
    /// evidence or allocation failures.
    pub fn certify<R: SnapshotRangeInput>(
        set: &NativeShardSet,
        trust: CertifiedShardSet,
        projection: &SnapshotProjection,
        reader: &mut SnapshotReader<R>,
    ) -> Result<Self, ShardQueryError> {
        let id = trust.identity();
        if id != set.identity()
            || id.state != *projection.state()
            || id.variant != projection.variant()
            || id.dataset != *projection.dataset_digest()
        {
            return Err(ShardQueryError::Selection);
        }
        let admitted = dataset_from_gts_v2_snapshot(projection).map_err(|e| {
            Shared::try_new(e).map_or(ShardQueryError::Allocation, ShardQueryError::Rdf)
        })?;
        if !admitted.losses.entries().is_empty() || admitted.coalesced_quads != 0 {
            return Err(ShardQueryError::Normalization);
        }
        let mut names = purrdf_core::FastMap::default();
        let mut resident = Resident;
        let mut memory = Memory::new(&mut resident);
        let mut triples = false;
        for t in admitted.import().terms() {
            let iri = match t {
                Term::Typed { datatype, .. } => {
                    let Some(Term::Iri(iri)) = admitted.import().term(*datatype) else {
                        return Err(ShardQueryError::Term);
                    };
                    iri.as_ref()
                }
                Term::Language {
                    direction: None, ..
                } => purrdf_iri::vocab::rdf::LANG_STRING,
                Term::Language { .. } => purrdf_iri::vocab::rdf::DIR_LANG_STRING,
                Term::Triple(_) => {
                    triples = true;
                    continue;
                }
                _ => continue,
            };
            if !names.contains_key(iri) {
                let required = names
                    .len()
                    .checked_add(1)
                    .ok_or(ShardQueryError::Capacity)?;
                purrdf_core::hash::reserve_map_with_memory(&mut names, required, &mut memory)?;
                names.insert(iri, ());
            }
        }
        let mut sorted = Vec::new();
        memory.reserve(&mut sorted, names.len())?;
        sorted.extend(names.into_keys());
        sorted.sort_unstable();
        Self::bind(set, trust, reader, sorted, triples)
    }

    fn bind<R: SnapshotRangeInput>(
        set: &NativeShardSet,
        trust: CertifiedShardSet,
        reader: &mut SnapshotReader<R>,
        sorted: Vec<&str>,
        triples: bool,
    ) -> Result<Self, ShardQueryError> {
        let id = trust.identity();
        let mut resident = Resident;
        let mut memory = Memory::new(&mut resident);
        let dictionary = set.dictionary(&trust)?;
        let mut datatypes = Vec::new();
        memory.reserve(&mut datatypes, sorted.len())?;
        let mut extra = 0u64;
        for name in sorted {
            let rows = complete(
                dictionary.term_rank(reader, NativeTermKey::Iri(name))?,
                None,
            )?;
            let id = if let Some(&n) = rows.first() {
                Id::Wire(NonZeroU64::new(n).ok_or(ShardQueryError::Term)?)
            } else {
                extra = extra.checked_add(1).ok_or(ShardQueryError::Capacity)?;
                Id::Datatype(datatypes.len())
            };
            datatypes.push((memory.string(name)?, ShardTermId(id)));
        }
        let term_count = set.counts()[0]
            .checked_add(extra)
            .ok_or(ShardQueryError::Capacity)?;
        // Canonical blank positions belong to the projected dataset in the selected
        // history. A second immutable publication of that source keeps these names.
        let mut scope = purrdf_hash::blake3::Hasher::new();
        scope
            .update(&id.history)
            .update(&id.state)
            .update(&id.dataset);
        let mut blank_prefix = String::new();
        memory.reserve_string(&mut blank_prefix, 65)?;
        blank_prefix.push('b');
        purrdf_hash::hex::encode_into(scope.finalize().as_bytes(), &mut blank_prefix);
        Ok(Self {
            trust,
            datatypes,
            blank_prefix,
            term_count,
            triples,
        })
    }
    fn datatype(&self, name: &str) -> Option<ShardTermId> {
        self.datatypes
            .binary_search_by(|(k, _)| k.as_str().cmp(name))
            .ok()
            .map(|i| self.datatypes[i].1)
    }
}

/// Independent limits for native transport, result rows per probe, and live query workspace.
#[derive(Debug, Clone, Copy)]
pub struct ShardQueryLimits {
    /// Cumulative physical and decoded transport budgets shared across the set and every member.
    pub transport: SnapshotBounds,
    /// Maximum materialized rows of a single probe.
    pub rows: usize,
    /// Maximum charge for range caches and member transports. Strict SPARQL
    /// also charges terms, result rows, missing-data evidence and evaluator workspace.
    /// Native block and translation scratch, compound scans and their solution
    /// bags use separate transport and composition limits.
    pub workspace: u64,
}

struct Operation<R, F, T> {
    reader: SnapshotReader<Cached<R>>,
    members: Sources<F, T>,
    pages: ShardPageEvidence,
    probes: Probes,
}

#[derive(Clone, Copy)]
enum ProbeKind<'a> {
    Pattern,
    Ordered,
    Range(purrdf_core::AnnotationValueRange<'a>),
}

/// A fresh, fallible SPARQL dataset view over a certified immutable shard set.
/// Supply one transport for the set and resolve each pinned member to its immutable extent.
pub struct ShardDatasetView<'a, R, F, T> {
    set: &'a NativeShardSet,
    proof: &'a StrictShardProjection,
    pages: Option<PageAccess<'a>>,
    operation: Mutex<Operation<R, F, T>>,
    active: Active,
    account: Account,
    limits: ShardQueryLimits,
}
impl<R, F, T> fmt::Debug for ShardDatasetView<'_, R, F, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ShardDatasetView")
            .field("selection", &self.set.identity())
            .field("limits", &self.limits)
            .finish_non_exhaustive()
    }
}

impl<'a, R: SnapshotRangeInput, F, T: SnapshotRangeInput> ShardDatasetView<'a, R, F, T>
where
    F: FnMut(&ShardMember) -> Result<Option<(u64, T)>, SnapshotError>,
{
    /// Start an operation with an empty range cache and fresh limits.
    ///
    /// # Errors
    /// Refuses a proof for another selection or an allocation failure.
    pub fn new(
        set: &'a NativeShardSet,
        proof: &'a StrictShardProjection,
        transport: (u64, R),
        resolve: F,
        limits: ShardQueryLimits,
    ) -> Result<Self, ShardQueryError> {
        if set.identity() != proof.trust.identity() {
            return Err(ShardQueryError::Selection);
        }
        let account = Account::new(limits.workspace)?;
        let (size, ranges) = transport;
        let reader = SnapshotReader::new(size, limits.transport, Cached::new(ranges, &account));
        let members = Sources::new(resolve, &account);
        Ok(Self {
            set,
            proof,
            pages: None,
            operation: Mutex::new(Operation {
                reader,
                members,
                pages: ShardPageEvidence::default(),
                probes: Probes::new(&account, limits.rows),
            }),
            active: Active::default(),
            account,
            limits,
        })
    }
    fn read<V>(
        &self,
        run: impl FnOnce(&mut Operation<R, F, T>) -> Result<V, ShardQueryError>,
    ) -> Result<V, ShardQueryError> {
        let mut op = self
            .operation
            .lock()
            .map_err(|_| self.account.fail(ShardQueryError::Interrupted))?;
        if let Some(err) = &self.account.usage().failure {
            return Err(err.clone());
        }
        // A host callback can unwind while the operation is locked.
        // Cursors own only the account and their rows. Publish interruption
        // there before unwinding releases the operation mutex.
        struct PendingRead<'a>(Option<&'a Account>);
        impl Drop for PendingRead<'_> {
            fn drop(&mut self) {
                if let Some(account) = self.0 {
                    account.fail(ShardQueryError::Interrupted);
                }
            }
        }
        let mut pending = PendingRead(Some(&self.account));
        let result = run(&mut op).map_err(|e| self.account.fail(e));
        pending.0 = None;
        // Publish failures before the next consumer can acquire the lock.
        drop(op);
        result
    }
    fn graph_ranks(&self, graph: Option<NonZeroU64>) -> impl Iterator<Item = ShardTermId> + '_ {
        self.read(|op| {
            let mut grant = self.account.grant();
            let answer = self
                .set
                .dictionary(&self.proof.trust)?
                .graph_inventory_with_row_memory(
                    &mut op.reader,
                    graph,
                    self.limits.rows,
                    &mut grant.memory(),
                )?;
            Ok((complete(answer, Some(&self.account))?, grant))
        })
        .into_iter()
        .flat_map(|(rows, grant)| {
            rows.into_iter().map(move |(g, _)| {
                let _hold = &grant;
                ShardTermId(Id::Wire(
                    NonZeroU64::new(g).expect("verified P10 named graph rank"),
                ))
            })
        })
        .take_while(|_| self.read_error().is_none())
    }
    fn scan(
        &self,
        s: Option<ShardTermId>,
        p: Option<ShardTermId>,
        o: Option<ShardTermId>,
        g: GraphMatch<ShardTermId>,
        kind: ProbeKind<'_>,
    ) -> Result<Rows<'_>, ShardQueryError> {
        let mut grant = self.account.grant();
        let pattern = || {
            let mut slots = [None; 3];
            for (dst, term) in slots.iter_mut().zip([s, p, o]) {
                if let Some(ShardTermId(id)) = term {
                    let Id::Wire(n) = id else { return None };
                    *dst = Some(n);
                }
            }
            let graph = match g {
                GraphMatch::Default => NativeGraphScope::Default,
                GraphMatch::Any => NativeGraphScope::Any,
                GraphMatch::Named(ShardTermId(Id::Wire(n))) => NativeGraphScope::Named(n),
                GraphMatch::Named(_) => return None,
            };
            Some(NativePattern { slots, graph })
        };
        let Some(pattern) = pattern() else {
            return Ok(Rows::Owned(Vec::new(), grant));
        };
        self.read(|op| {
            let range = match kind {
                ProbeKind::Range(range) => Some(range),
                ProbeKind::Pattern => None,
                ProbeKind::Ordered => {
                    op.probes.evidence.ordered = op.probes.evidence.ordered.saturating_add(1);
                    None
                }
            };
            // A filtered descriptor result does not cover an ordinary scan.
            // Required discovery also runs independently for each invocation.
            let reuse = range.is_none() && self.pages.as_ref().is_some_and(PageAccess::accelerator);
            if reuse && let Some(rows) = op.probes.get(&self.active, pattern)? {
                return Ok(rows);
            }
            if matches!(kind, ProbeKind::Ordered)
                && let Some(rows) = op.probes.point(&self.active, pattern)?
            {
                return Ok(rows);
            }
            let plan = match &self.pages {
                Some(pages) => PageOutcome::strict(
                    pages.plan(
                        &mut op.reader,
                        &mut op.pages,
                        PageProbe::Pattern(pattern, range),
                        self.limits.rows,
                        &mut grant,
                    ),
                    &grant,
                )?,
                None => AccessPlan::Core,
            };
            let rows = match plan {
                AccessPlan::Core => self.core_rows(op, pattern, &mut grant)?,
                AccessPlan::Absent => Vec::new(),
                AccessPlan::Values(rows) => {
                    for candidate @ &[s, _, o, _] in &rows {
                        let mut exact = pattern;
                        exact.slots[0] = NonZeroU64::new(s);
                        exact.slots[2] = NonZeroU64::new(o);
                        let mut scratch = self.account.grant();
                        let witnesses = self.core_rows(op, exact, &mut scratch)?;
                        if witnesses.as_slice() != core::slice::from_ref(candidate) {
                            return Err(ShardQueryError::Selection);
                        }
                    }
                    rows
                }
            };
            if reuse {
                op.probes.retain(&self.active, pattern, rows, grant)
            } else {
                Ok(Rows::Owned(rows, grant))
            }
        })
    }

    fn core_rows(
        &self,
        op: &mut Operation<R, F, T>,
        pattern: NativePattern,
        grant: &mut Grant,
    ) -> Result<Vec<[u64; 4]>, ShardQueryError> {
        op.probes.evidence.started = op.probes.evidence.started.saturating_add(1);
        let answer = self.set.scan_with_row_memory(
            &mut op.reader,
            &self.proof.trust,
            pattern,
            QuadOrder::Spog,
            self.limits.rows,
            |m| op.members.resolve(m),
            &mut grant.memory(),
        )?;
        op.probes.evidence.rows = op
            .probes
            .evidence
            .rows
            .saturating_add(answer.rows.len() as u64);
        if !answer.missing.is_empty() {
            return Err(self
                .account
                .retain_missing(answer.missing, ShardQueryError::Incomplete));
        }
        if answer.output_limited {
            return Err(ShardQueryError::Capacity);
        }
        Ok(answer.rows)
    }
}

impl<R: SnapshotRangeInput, F, T: SnapshotRangeInput> DatasetView for ShardDatasetView<'_, R, F, T>
where
    F: FnMut(&ShardMember) -> Result<Option<(u64, T)>, SnapshotError>,
{
    type Id = ShardTermId;
    type ReadError = ShardQueryError;

    fn visit_read_error<'error>(
        error: &'error Self::ReadError,
        visitor: &mut dyn purrdf_hash::error::ErrorVisitor<'error>,
    ) {
        purrdf_hash::error::StructuredError::visit(error, visitor);
    }
    type ProbePlan = ();
    type TermGuard<'a>
        = ShardTermGuard
    where
        Self: 'a;
    fn read_error(&self) -> Option<Self::ReadError> {
        if self.operation.is_poisoned() {
            return Some(self.account.fail(ShardQueryError::Interrupted));
        }
        self.account.usage().failure.clone()
    }
    fn reserve_workspace(
        &self,
        bytes: u64,
    ) -> Result<impl WorkspaceReservation<Error = Self::ReadError> + '_, Self::ReadError> {
        let mut grant = self.account.grant();
        grant.resize(bytes)?;
        Ok(grant)
    }
    fn reserve_owned_workspace(
        &self,
        bytes: u64,
    ) -> Option<Result<purrdf_core::OwnedWorkspaceReservation<Self::ReadError>, Self::ReadError>>
    {
        Some(self.account.owned(bytes))
    }
    fn storage_live_budget(&self) -> Option<u64> {
        Some(self.limits.workspace)
    }
    fn quads(&self) -> impl Iterator<Item = QuadIds<Self::Id>> + '_ {
        self.quads_for_pattern(None, None, None, GraphMatch::Any)
    }
    fn quads_for_pattern(
        &self,
        s: Option<Self::Id>,
        p: Option<Self::Id>,
        o: Option<Self::Id>,
        g: GraphMatch<Self::Id>,
    ) -> impl Iterator<Item = QuadIds<Self::Id>> + '_ {
        self.quads_for_value_range(
            &(),
            [s, p, o],
            g,
            purrdf_core::AnnotationValueRange::default(),
        )
    }
    fn quads_for_value_range(
        &self,
        (): &(),
        [s, p, o]: [Option<Self::Id>; 3],
        g: GraphMatch<Self::Id>,
        range: purrdf_core::AnnotationValueRange<'_>,
    ) -> impl Iterator<Item = QuadIds<Self::Id>> + '_ {
        let kind = if range.lower.is_some() || range.upper.is_some() {
            ProbeKind::Range(range)
        } else {
            ProbeKind::Pattern
        };
        // A failed scan records its error on the view before returning.
        SubjectCursor::new(self.scan(s, p, o, g, kind).ok())
    }
    fn may_scan_in_subject_order(
        &self,
        predicate: Option<Self::Id>,
        object: Option<Self::Id>,
        graph: GraphMatch<Self::Id>,
    ) -> bool {
        // A broad ordered arm must fit even when a selective driver would
        // otherwise let a point lookup succeed at a much smaller row limit.
        self.pages.as_ref().is_some_and(PageAccess::accelerator)
            && self.cardinality_estimate(None, predicate, object, graph) <= self.limits.rows as u64
    }
    fn subject_join_headroom(&self, arms: usize) -> Option<u64> {
        // Model the native scan's push growth. All arms can retain a full
        // buffer and one can still be replacing its previous allocation.
        // The scanner checks its row limit before appending a match.
        let rows = self.set.counts()[1].min(self.limits.rows as u64);
        let Ok(bound) = usize::try_from(rows) else {
            return Some(0);
        };
        let (mut previous, mut capacity) = (0, 0);
        while capacity < bound {
            previous = capacity;
            let Ok(next) =
                purrdf_lex::allocation::growth_capacity::<[u64; 4]>(capacity, capacity + 1)
            else {
                return Some(0);
            };
            capacity = next;
        }
        let rows = (capacity as u64)
            .saturating_mul(arms as u64)
            .saturating_add(previous as u64)
            .saturating_mul(size_of::<[u64; 4]>() as u64);
        let book = self.account.usage();
        let available = book.limit - book.live;
        drop(book);
        Some(available.saturating_sub(rows))
    }
    fn ordered_subject_quads(
        &self,
        stream: StatisticsStream,
        first: Option<Self::Id>,
        last: Option<Self::Id>,
        predicate: Option<Self::Id>,
        object: Option<Self::Id>,
        graph: GraphMatch<Self::Id>,
    ) -> Option<impl SubjectOrderedScan<Self::Id> + '_> {
        if !self.may_scan_in_subject_order(predicate, object, graph) {
            return None;
        }
        // Strict projections have a single asserted stream. The source
        // already translates and sorts every contributing member in SPOG order.
        let rows = if stream == StatisticsStream::Asserted
            && first.zip(last).is_none_or(|(a, b)| a <= b)
        {
            // Decline intervals even on a cache hit. The evaluator then
            // requests only the exact subjects reached by its driver.
            if first != last {
                return None;
            }
            self.scan(first, predicate, object, graph, ProbeKind::Ordered)
                .ok()
        } else {
            None
        };
        Some(SubjectCursor::new(rows))
    }
    fn probe_plan(&self, _: bool, _: bool, _: bool, _: GraphMatch<Self::Id>) {}
    fn excludes_positive_path(
        &self,
        from: Self::Id,
        predicate: Self::Id,
        to: Self::Id,
        graph: GraphMatch<Self::Id>,
    ) -> Result<bool, Self::ReadError> {
        let Some(pages) = &self.pages else {
            return Ok(false);
        };
        let [Id::Wire(s), Id::Wire(p), Id::Wire(o)] = [from.0, predicate.0, to.0] else {
            return Ok(false);
        };
        let g = match graph {
            GraphMatch::Default => 0,
            GraphMatch::Named(ShardTermId(Id::Wire(rank))) => rank.get(),
            _ => return Ok(false),
        };
        let probe = PageProbe::Path {
            graph: g,
            predicate: p.get(),
            from: s.get(),
            to: o.get(),
        };
        self.read(|op| {
            let mut grant = self.account.grant();
            Ok(matches!(
                PageOutcome::strict(
                    pages.plan(
                        &mut op.reader,
                        &mut op.pages,
                        probe,
                        self.limits.rows,
                        &mut grant
                    ),
                    &grant
                )?,
                AccessPlan::Absent
            ))
        })
    }
    fn quads_for_pattern_with_plan(
        &self,
        (): &(),
        s: Option<Self::Id>,
        p: Option<Self::Id>,
        o: Option<Self::Id>,
        g: GraphMatch<Self::Id>,
    ) -> impl Iterator<Item = QuadIds<Self::Id>> + '_ {
        self.quads_for_pattern(s, p, o, g)
    }
    fn cardinality_estimate(
        &self,
        s: Option<Self::Id>,
        p: Option<Self::Id>,
        o: Option<Self::Id>,
        g: GraphMatch<Self::Id>,
    ) -> u64 {
        let [terms, quads, graphs] = self.set.counts();
        let mut bound = match g {
            GraphMatch::Any => graphs.saturating_add(1),
            GraphMatch::Default => 1,
            GraphMatch::Named(ShardTermId(Id::Wire(rank)))
                if rank.get() <= terms && graphs != 0 =>
            {
                1
            }
            GraphMatch::Named(_) => return 0,
        };
        for slot in [s, p, o] {
            match slot {
                None => bound = bound.saturating_mul(terms),
                Some(ShardTermId(Id::Wire(rank))) if rank.get() <= terms => {}
                Some(_) => return 0,
            }
        }
        bound.min(quads)
    }
    fn workspace_candidate_bound(
        &self,
        s: Option<Self::Id>,
        p: Option<Self::Id>,
        o: Option<Self::Id>,
        g: GraphMatch<Self::Id>,
    ) -> Result<Option<u64>, Self::ReadError> {
        // The manifest bound is pure and includes every candidate in a strict
        // P3 projection. One checkpoint suffices because it performs no reads.
        let bound = self.cardinality_estimate(s, p, o, g);
        self.read_error().map_or(Ok(Some(bound)), Err)
    }
    fn star_estimate(
        &self,
        graph: GraphMatch<Self::Id>,
        predicate: Self::Id,
        object: Option<Self::Id>,
        companions: impl Iterator<Item = Self::Id> + Clone,
    ) -> Option<u64> {
        self.pages
            .as_ref()?
            .statistics
            .as_ref()?
            .estimate(graph, predicate, object, &companions)
    }
    fn stats_fingerprint(&self) -> u64 {
        // The certified manifest commits to every count used by the planner.
        let estimates = self
            .pages
            .as_ref()
            .is_some_and(|pages| pages.statistics.is_some());
        purrdf_hash::fixed::hash_one(&(self.set.identity().manifest, estimates))
    }
    fn term_count(&self) -> u64 {
        self.proof.term_count
    }
    fn capabilities(&self) -> purrdf_core::RdfStoreCapabilities {
        purrdf_core::RdfStoreCapabilities {
            named_graphs: self.set.counts()[2] != 0,
            quoted_triples: self.proof.triples,
            ..purrdf_core::RdfStoreCapabilities::plain_rdf()
        }
    }
    fn statement_layer_is_empty(&self) -> bool {
        true
    }
    fn resolve(&self, id: Self::Id) -> Result<Self::TermGuard<'_>, Self::ReadError> {
        self.resolve_id(id)
    }
    fn term_id_by_value(&self, value: &TermValue) -> Result<Option<Self::Id>, Self::ReadError> {
        self.lookup_value(value)
    }
    fn named_graphs(&self) -> impl Iterator<Item = Self::Id> + '_ {
        self.graph_ranks(None)
    }
    fn has_named_graph(&self, graph: Self::Id) -> bool {
        let Id::Wire(rank) = graph.0 else {
            return false;
        };
        self.graph_ranks(Some(rank)).next().is_some()
    }
}
impl<R: SnapshotRangeInput, F, T: SnapshotRangeInput> FallibleDatasetView
    for ShardDatasetView<'_, R, F, T>
where
    F: FnMut(&ShardMember) -> Result<Option<(u64, T)>, SnapshotError>,
{
    type Error = ShardQueryError;
    type Evidence = ShardQueryEvidence;
    fn operation_status(&self) -> ViewOperationStatus<Self::Error, Self::Evidence> {
        let op = self.operation.lock().unwrap_or_else(|poison| {
            self.account.fail(ShardQueryError::Interrupted);
            poison.into_inner()
        });
        let book = self.account.usage();
        let evidence = ShardQueryEvidence {
            selection: self.set.identity(),
            traffic: op.reader.traffic(),
            pages: op.pages,
            scans: op.probes.evidence,
            live_bytes: book.live,
            peak_bytes: book.peak,
        };
        drop(op);
        match &book.failure {
            None => ViewOperationStatus::Ready { evidence },
            Some(e) => ViewOperationStatus::Failed {
                error: e.clone(),
                evidence,
            },
        }
    }
}

/// Proof-bearing core scans of one strictly certified public projection.
/// Use a fresh view for each operation. Only a certified exclusion can
/// decide absence before the corresponding core scan.
pub trait ShardScans:
    FallibleDatasetView<Id = ShardTermId, Error = ShardQueryError, Evidence = ShardQueryEvidence>
{
    /// Return the binding of the global dictionary used for every step.
    fn scan_source(&self) -> compound::ScanSource;

    /// Compose the actual range scans and retain global rank witnesses.
    /// The transport cache uses the view's workspace. Separate row, scan
    /// and pair limits bound the returned proof and intermediate bags.
    ///
    /// # Errors
    /// Refuses an unsupported descriptor, a mismatched binding, a resource limit,
    /// or a failed read. A withheld extent yields incomplete evidence.
    fn compose<'q>(
        &self,
        first: compound::Driver<'q, '_>,
        steps: &[compound::Step<'q>],
        limits: compound::Limits,
    ) -> Result<compound::Solutions<'q>, ShardQueryError>;
}

impl<R: SnapshotRangeInput, F, T: SnapshotRangeInput> ShardScans for ShardDatasetView<'_, R, F, T>
where
    F: FnMut(&ShardMember) -> Result<Option<(u64, T)>, SnapshotError>,
{
    fn scan_source(&self) -> compound::ScanSource {
        self.proof.trust.into()
    }

    fn compose<'q>(
        &self,
        first: compound::Driver<'q, '_>,
        steps: &[compound::Step<'q>],
        mut limits: compound::Limits,
    ) -> Result<compound::Solutions<'q>, ShardQueryError> {
        limits.rows = limits.rows.min(self.limits.rows);
        self.read(|op| {
            let bag = compound::evaluate_shards(
                first,
                steps,
                limits,
                self.set,
                &self.proof.trust,
                &mut op.reader,
                |reader, pattern| {
                    let Some(pages) = &self.pages else {
                        return Ok(compound::Probe::Core);
                    };
                    let probe = pattern.map_or(PageProbe::Discovery, |pattern| {
                        PageProbe::Pattern(pattern, None)
                    });
                    match pages.plan(
                        reader,
                        &mut op.pages,
                        probe,
                        limits.rows,
                        &mut self.account.grant(),
                    )? {
                        PageOutcome::Ready(AccessPlan::Core) => Ok(compound::Probe::Core),
                        PageOutcome::Ready(_) => Err(SnapshotError::Selector),
                        PageOutcome::Excluded(exclusion, entry) => {
                            Ok(compound::Probe::Excluded(exclusion, entry))
                        }
                        PageOutcome::Missing(blocks) => Ok(compound::Probe::Missing(blocks)),
                    }
                },
                |member| op.members.resolve(member),
            )
            .map_err(|cause| {
                Shared::try_new(cause)
                    .map_or(ShardQueryError::Allocation, ShardQueryError::Compound)
            })?;
            let counters = &mut op.probes.evidence;
            for (scan, request) in bag.scans().iter().zip(bag.requests()) {
                // A global dictionary miss decides the request before
                // any quad scan starts, including on a reused request.
                if let compound::Scan::Shards(answer) = scan {
                    counters.started = counters.started.saturating_add(1);
                    counters.reused = counters.reused.saturating_add(request.reused);
                    counters.rows = counters.rows.saturating_add(answer.rows.len() as u64);
                }
            }
            Ok(bag)
        })
    }
}
