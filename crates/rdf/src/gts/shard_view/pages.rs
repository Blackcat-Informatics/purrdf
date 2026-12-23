// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! A descriptor can decide a negative probe before opening a member.
//! Positive candidates still flow through the ordinary core cursor.

use super::{
    Grant, GraphMatch, Id, NativeGraphScope, NativePattern, ShardDatasetView, ShardQueryError,
    ShardTermId,
};
use purrdf_gts::v2::snapshot::native::{
    MissingSnapshotBlock, ShardMember, compound::DomainExclusion,
};
use purrdf_gts::v2::snapshot::{
    CatalogCertificate, CertifiedPages, DescriptorBlock, DescriptorCore, DescriptorEffect,
    DescriptorFinding, DescriptorInspection, DescriptorInvocation, DescriptorLimits,
    DescriptorOutcome, DescriptorQuery, DescriptorRef, PageFamily, PageFilter, PageKey, QueryClass,
    SnapshotError, SnapshotRangeInput, SnapshotReader, SnapshotSelection,
};
use purrdf_lex::allocation::Resident;

/// How a shard query uses the publication's paged descriptors.
/// A view without an explicit mode performs core scans alone.
#[derive(Clone, Copy, Debug)]
pub enum ShardPageMode<'a> {
    /// Use eligible optional pages. A withheld page leaves the core scan in charge.
    Accelerator,
    /// Use eligible optional pages without preloading planner statistics.
    FixedPlan,
    /// Discover and verify every required claim for the probe's class.
    Required {
        /// Bounds on catalog traversal.
        limits: DescriptorLimits,
        /// Previously verified catalog projection for this manifest, when available.
        certificate: Option<&'a CatalogCertificate>,
    },
}

/// Descriptor work in one query. The transport totals include its range reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct ShardPageEvidence {
    /// Complete characteristic sets available for join ranking.
    pub characteristic_sets: u64,
    /// Number of payloads considered under the selected invocation.
    pub inspected: u64,
    /// Number of complete negative probes that avoided core traversal.
    pub excluded: u64,
    /// Ordered value candidates passed to the source, including residuals.
    pub value_candidates: u64,
    /// First descriptor finding, including any withheld block identity.
    pub first_finding: Option<DescriptorFinding>,
}

impl purrdf_hash::error::StructuredError for ShardPageEvidence {
    purrdf_hash::error_visit! {
        @record self { characteristic_sets, inspected, excluded, value_candidates, first_finding } => "gts-shard-query-pages" {
            "characteristic_sets" => Unsigned(u128::from(self.characteristic_sets)),
            "inspected" => Unsigned(u128::from(self.inspected)),
            "excluded" => Unsigned(u128::from(self.excluded)),
            "value_candidates" => Unsigned(u128::from(self.value_candidates)),
            "finding" => Value(self.first_finding.as_ref().map_or(
                purrdf_hash::error::ErrorValue::Absent,
                |finding| purrdf_hash::error::ErrorValue::Code(finding.code())
            )),
            "location" => Value(match &self.first_finding {
                Some(DescriptorFinding::Capacity(location)
                    | DescriptorFinding::Certification(location)
                    | DescriptorFinding::Withheld(location)) => purrdf_hash::error::ErrorValue::Record(location),
                _ => purrdf_hash::error::ErrorValue::Absent,
            }),
        }
    }
}

pub(super) struct PageAccess<'a> {
    selection: &'a SnapshotSelection,
    proofs: &'a [CertifiedPages],
    mode: ShardPageMode<'a>,
    pub(super) statistics: Option<JoinStatistics>,
}

pub(super) struct JoinStatistics {
    graph: u64,
    predicate: u64,
    total: u64,
    subjects: u64,
    frequencies: Vec<(u64, u64)>,
    sets: Vec<(Vec<u64>, u64)>,
    _charge: Grant,
}

impl JoinStatistics {
    fn read(
        proof: &CertifiedPages,
        io: &mut SnapshotReader<impl SnapshotRangeInput>,
        root: &DescriptorBlock,
        limit: usize,
        mut charge: Grant,
    ) -> Result<Self, SnapshotError> {
        let PageFamily::Statistics(graph, predicate, _) = proof.family() else {
            return Err(SnapshotError::Selector);
        };
        let mut counts = None;
        let mut frequencies = Vec::new();
        let mut sets = Vec::new();
        let mut memory = charge.memory();
        proof.visit(io, root, PageFilter::All, limit, |row| {
            match row.key {
                PageKey::Totals(total, subjects, _) => counts = Some((total, subjects)),
                PageKey::Frequency(rank, n) => memory
                    .push(&mut frequencies, (rank, n))
                    .map_err(SnapshotError::Storage)?,
                PageKey::Predicates(list, n) => {
                    // The native decoder owns one scratch row. Transfer the
                    // complete list capacity before retaining that row.
                    memory
                        .add_bytes(list.capacity() * size_of::<u64>())
                        .map_err(SnapshotError::Storage)?;
                    memory
                        .push(&mut sets, (list, n))
                        .map_err(SnapshotError::Storage)?;
                }
                _ => return Err(SnapshotError::Structure),
            }
            Ok(())
        })?;
        let (total, subjects) = counts.ok_or(SnapshotError::Structure)?;
        Ok(Self {
            graph,
            predicate,
            total,
            subjects,
            frequencies,
            sets,
            _charge: charge,
        })
    }

    pub(super) fn estimate(
        &self,
        graph: GraphMatch<ShardTermId>,
        predicate: ShardTermId,
        object: Option<ShardTermId>,
        companions: &(impl Iterator<Item = ShardTermId> + Clone),
    ) -> Option<u64> {
        let g = match graph {
            GraphMatch::Default => 0,
            GraphMatch::Named(ShardTermId(Id::Wire(rank))) => rank.get(),
            _ => return None,
        };
        if g != self.graph || !matches!(predicate.0, Id::Wire(p) if p.get() == self.predicate) {
            return None;
        }
        if self.subjects == 0 {
            return Some(0);
        }
        let rows = match object {
            None => self.total,
            Some(ShardTermId(Id::Wire(rank))) => {
                self.frequencies
                    .iter()
                    .find(|(key, _)| *key == rank.get())?
                    .1
            }
            Some(_) => return None,
        };
        let covered = self
            .sets
            .iter()
            .filter(|(list, _)| {
                companions.clone().all(
                    |id| matches!(id.0, Id::Wire(rank) if list.binary_search(&rank.get()).is_ok()),
                )
            })
            .map(|(_, n)| *n)
            .sum::<u64>();
        // Characteristic sets partition the certified subjects. Use the
        // observed share as a selectivity estimate even for a frequent object.
        u64::try_from(u128::from(rows) * u128::from(covered) / u128::from(self.subjects)).ok()
    }
}

impl<'a, R: SnapshotRangeInput, F, T: SnapshotRangeInput> ShardDatasetView<'a, R, F, T>
where
    F: FnMut(&ShardMember) -> Result<Option<(u64, T)>, SnapshotError>,
{
    /// Enable descriptor probes for this fresh view. Use local certificates from
    /// the same public selection. A path certificate applies only to its graph
    /// and predicate. A domain certificate applies only to bound roles.
    /// In accelerator mode, a supplied optional statistics certificate
    /// loads the planner rows once against the view's workspace grant.
    ///
    /// # Errors
    /// Returns a selection error for another publication, scope or repeated family,
    /// or the transport or storage error from loading statistics.
    /// Required probes report unsupported claims and missing deciding extents
    /// through the view's operation status.
    pub fn with_query_pages(
        mut self,
        selection: &'a SnapshotSelection,
        proofs: &'a [CertifiedPages],
        mode: ShardPageMode<'a>,
    ) -> Result<Self, ShardQueryError> {
        let identity = self.set.identity();
        let binding = selection.binding();
        if selection.publication() != identity.publication
            || binding.state != identity.state
            || binding.variant != identity.variant
            || binding.manifest.digest != identity.manifest
            || selection.dataset() != identity.dataset
        {
            return Err(ShardQueryError::Selection);
        }
        for (index, proof) in proofs.iter().enumerate() {
            if !proof
                .scope()
                .covers(binding, identity.dataset, 1, proof.entry().descriptor)
                || proofs[..index]
                    .iter()
                    .any(|p| p.family().codes() == proof.family().codes())
            {
                return Err(ShardQueryError::Selection);
            }
        }
        let mut statistics = None;
        if matches!(mode, ShardPageMode::Accelerator)
            && let Some(proof) = proofs.iter().find(|p| {
                matches!(p.family(), PageFamily::Statistics(..)) && p.entry().requirement == 2
            })
        {
            self.read(|op| {
                selection.judge_descriptors(
                    &mut op.reader,
                    DescriptorCore::unscanned(&binding),
                    DescriptorQuery {
                        class: QueryClass::Pattern,
                        audience: 1,
                        invocation: DescriptorInvocation::Accelerator(&[proof.entry()]),
                    },
                    |io, _, root| {
                        statistics = Some(JoinStatistics::read(
                            proof,
                            io,
                            root,
                            self.limits.rows,
                            self.account.grant(),
                        )?);
                        Ok(DescriptorInspection::Advisory)
                    },
                    |_, effect| {
                        op.pages.inspected = op.pages.inspected.saturating_add(1);
                        if let DescriptorEffect::Finding(finding) = effect {
                            op.pages.first_finding.get_or_insert(finding);
                        }
                    },
                )?;
                op.pages.characteristic_sets =
                    statistics.as_ref().map_or(0, |s| s.sets.len() as u64);
                Ok(())
            })?;
        }
        self.pages = Some(PageAccess {
            selection,
            proofs,
            mode,
            statistics,
        });
        Ok(self)
    }
}

#[derive(Clone, Copy)]
pub(super) enum PageProbe<'a> {
    Discovery,
    Pattern(NativePattern, Option<purrdf_core::AnnotationValueRange<'a>>),
    Path {
        graph: u64,
        predicate: u64,
        from: u64,
        to: u64,
    },
}

pub(super) enum AccessPlan {
    Core,
    Absent,
    Values(Vec<[u64; 4]>),
}

pub(super) enum PageOutcome<'a> {
    Ready(AccessPlan),
    Excluded(DomainExclusion<'a>, DescriptorRef),
    Missing(Vec<MissingSnapshotBlock>),
}

impl PageOutcome<'_> {
    pub(super) fn strict(
        result: Result<Self, SnapshotError>,
        grant: &Grant,
    ) -> Result<AccessPlan, ShardQueryError> {
        match result {
            Ok(Self::Ready(plan)) => Ok(plan),
            Ok(Self::Excluded(..)) => Ok(AccessPlan::Absent),
            Ok(Self::Missing(missing)) => Err(grant
                .account
                .retain_missing(missing, ShardQueryError::Missing)),
            Err(SnapshotError::DescriptorUnsupported { finding, missing }) => {
                let unsupported =
                    |missing| ShardQueryError::UnsupportedDescriptor { finding, missing };
                Err(if missing.is_empty() {
                    unsupported(None)
                } else {
                    grant
                        .account
                        .retain_missing(missing, |blocks| unsupported(Some(blocks)))
                })
            }
            Err(SnapshotError::Selector) => Err(ShardQueryError::Selection),
            Err(error) => Err(error.into()),
        }
    }
}

#[derive(Default)]
struct Findings<'a> {
    candidates: Option<Vec<[u64; 4]>>,
    domain: Option<(DomainExclusion<'a>, DescriptorRef)>,
}

impl PageProbe<'_> {
    fn applies(self, family: PageFamily) -> bool {
        match (self, family) {
            (
                Self::Path {
                    graph, predicate, ..
                },
                PageFamily::Paths(g, p),
            ) => graph == g && predicate == p,
            (
                Self::Pattern(pattern, range),
                PageFamily::Domains(g, p) | PageFamily::Values(g, p, _),
            ) => {
                let [s, pred, o] = pattern.slots;
                let scope = match pattern.graph {
                    NativeGraphScope::Default => 0,
                    NativeGraphScope::Named(rank) => rank.get(),
                    NativeGraphScope::Any | NativeGraphScope::NamedOnly => return false,
                };
                scope == g
                    && pred.is_some_and(|id| id.get() == p)
                    && match family {
                        PageFamily::Domains(..) => s.is_some() || o.is_some(),
                        _ => o.is_none() && range.and_then(|r| family.value_filter(r)).is_some(),
                    }
            }
            _ => false,
        }
    }

    fn inspect<'p>(
        self,
        proof: &'p CertifiedPages,
        io: &mut SnapshotReader<impl SnapshotRangeInput>,
        root: &DescriptorBlock,
        limit: usize,
        grant: &mut Grant,
        findings: &mut Findings<'p>,
    ) -> Result<DescriptorInspection, SnapshotError> {
        let scope = proof.scope();
        if self.applies(proof.family()) {
            match (self, proof.family()) {
                (Self::Discovery, _) => return Err(SnapshotError::Selector),
                (Self::Path { from, to, .. }, _) => {
                    if !proof.positive_path_candidate(io, root, from, to, limit)? {
                        return Ok(DescriptorInspection::Exclusion(scope));
                    }
                }
                (Self::Pattern(pattern, Some(range)), PageFamily::Values(g, p, _)) => {
                    let filter = proof
                        .family()
                        .value_filter(range)
                        .ok_or(SnapshotError::Selector)?;
                    let mut rows = grant.memory().try_scope(|memory| {
                        let mut rows = Vec::new();
                        proof.visit(io, root, filter, limit, |row| {
                            let PageKey::Value(_, s, o) = row.key else {
                                return Err(SnapshotError::Structure);
                            };
                            if pattern.slots[0].is_none_or(|rank| rank.get() == s) {
                                memory
                                    .push(&mut rows, [s, p, o, g])
                                    .map_err(SnapshotError::Storage)?;
                            }
                            Ok(())
                        })?;
                        Ok::<_, SnapshotError>(rows)
                    })?;
                    if rows.is_empty() {
                        return Ok(DescriptorInspection::Exclusion(scope));
                    }
                    // The ordinary shard view produces SPOG order. Both predicate
                    // and graph are fixed, irrespective of the descriptor's key.
                    rows.sort_unstable();
                    findings.candidates = Some(rows);
                }
                (Self::Pattern(pattern, _), _) => {
                    let [s, _, o] = pattern.slots;
                    for (role, id) in [(1, s), (2, o)] {
                        if let Some(rank) = id
                            && let Some(exclusion) =
                                DomainExclusion::check(proof, io, root, role, rank, limit)?
                        {
                            findings.domain = Some((exclusion, proof.entry().descriptor));
                            return Ok(DescriptorInspection::Exclusion(scope));
                        }
                    }
                }
            }
        }
        Ok(DescriptorInspection::Candidates(scope))
    }
}

impl<'a> PageAccess<'a> {
    fn certified(&self, entry: DescriptorRef) -> Option<&'a CertifiedPages> {
        self.proofs
            .iter()
            .find(|proof| proof.entry().descriptor.same_claim(entry))
    }

    pub(super) fn accelerator(&self) -> bool {
        matches!(
            self.mode,
            ShardPageMode::Accelerator | ShardPageMode::FixedPlan
        )
    }

    pub(super) fn plan<R: SnapshotRangeInput>(
        &self,
        reader: &mut SnapshotReader<R>,
        pages: &mut ShardPageEvidence,
        probe: PageProbe<'_>,
        limit: usize,
        grant: &mut Grant,
    ) -> Result<PageOutcome<'a>, SnapshotError> {
        let entry;
        let invocation = match self.mode {
            ShardPageMode::Accelerator | ShardPageMode::FixedPlan => {
                let Some(proof) = self
                    .proofs
                    .iter()
                    .filter(|p| p.entry().requirement == 2 && probe.applies(p.family()))
                    .max_by_key(|p| p.family().codes())
                else {
                    return Ok(PageOutcome::Ready(AccessPlan::Core));
                };
                entry = proof.entry();
                DescriptorInvocation::Accelerator(core::slice::from_ref(&entry))
            }
            ShardPageMode::Required {
                limits,
                certificate,
            } => DescriptorInvocation::Required {
                limits,
                certificate,
            },
        };
        let class = match probe {
            PageProbe::Discovery | PageProbe::Pattern(..) => QueryClass::Pattern,
            PageProbe::Path { .. } => QueryClass::Exists,
        };
        let mut missing = Ok(Vec::new());
        let mut rejection = None;
        let mut findings = Findings::default();
        let result = self.selection.judge_descriptors(
            reader,
            DescriptorCore::unscanned(&self.selection.binding()),
            DescriptorQuery {
                class,
                audience: 1,
                invocation,
            },
            |io, descriptor, root| {
                let Some(proof) = self.certified(descriptor) else {
                    return descriptor.inspect_uncertified_pages(io, root);
                };
                let outcome = probe.inspect(proof, io, root, limit, grant, &mut findings)?;
                if matches!(outcome, DescriptorInspection::Exclusion(_))
                    && let Some((_, entry)) = &mut findings.domain
                {
                    *entry = descriptor;
                }
                Ok(outcome)
            },
            |descriptor, effect| {
                if descriptor.is_some() {
                    pages.inspected = pages.inspected.saturating_add(1);
                }
                if let DescriptorEffect::Finding(finding) = effect {
                    pages.first_finding.get_or_insert(finding);
                    if matches!(self.mode, ShardPageMode::Required { .. })
                        && let Ok(entries) = &mut missing
                    {
                        let (location, capacity) = match finding {
                            DescriptorFinding::Withheld(at) => (at, false),
                            DescriptorFinding::Capacity(at)
                            | DescriptorFinding::Certification(at) => (at, true),
                            DescriptorFinding::Unverified => return,
                            DescriptorFinding::Unsupported
                            | DescriptorFinding::Binding
                            | DescriptorFinding::Payload => {
                                rejection.get_or_insert(finding);
                                return;
                            }
                        };
                        if let Err(error) =
                            Resident::push(entries, MissingSnapshotBlock { location, capacity })
                        {
                            missing = Err(error);
                        }
                    }
                }
            },
        )?;
        let missing = missing.map_err(SnapshotError::Storage)?;
        match result.outcome {
            DescriptorOutcome::Absent => {
                pages.excluded = pages.excluded.saturating_add(1);
                Ok(match findings.domain {
                    Some((exclusion, entry)) => PageOutcome::Excluded(exclusion, entry),
                    None => PageOutcome::Ready(AccessPlan::Absent),
                })
            }
            DescriptorOutcome::Incomplete => {
                if !missing.is_empty() {
                    return Ok(PageOutcome::Missing(missing));
                }
                if let Some(rows) = findings.candidates {
                    pages.value_candidates =
                        pages.value_candidates.saturating_add(rows.len() as u64);
                    return Ok(PageOutcome::Ready(AccessPlan::Values(rows)));
                }
                Ok(PageOutcome::Ready(AccessPlan::Core))
            }
            DescriptorOutcome::Unsupported => Err(SnapshotError::DescriptorUnsupported {
                finding: rejection.ok_or(SnapshotError::Selector)?,
                missing,
            }),
            DescriptorOutcome::Failed | DescriptorOutcome::Exact => Err(SnapshotError::Selector),
        }
    }
}
