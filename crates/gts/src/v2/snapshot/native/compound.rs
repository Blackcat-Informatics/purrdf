// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P10 §7 composition of public, independently certified native scans.
//! Both layouts rank the complete projection in §8.2 term order. Only
//! the global ranks of a shard set share this order with a native layout.

use super::{
    CertifiedShardSet, NativeAnswer, NativeAnswerGrade, NativeGraphScope, NativePattern,
    ShardAnswer,
};
use crate::v2::fields::push;
use crate::v2::snapshot::{
    AcceptedSnapshot, CertifiedPages, DescriptorRef, DescriptorScope, ProjectionVariant,
    SnapshotError, SnapshotLocation, SnapshotRangeInput, SnapshotRead, SnapshotReader,
};
use core::num::NonZeroU64;
use thin_rust_error::{ErrorValue, StructuredError};

/// A public projection under the P3 law and BLAKE3 state names.
/// Different physical layouts can serve the same projection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanSource {
    pub(in crate::v2) state: [u8; 32],
    pub(in crate::v2) variant: ProjectionVariant,
    pub(in crate::v2) dataset: [u8; 32],
    pub(in crate::v2) manifest: [u8; 32],
}

impl From<&AcceptedSnapshot<'_>> for ScanSource {
    fn from(value: &AcceptedSnapshot<'_>) -> Self {
        let s = value.selection();
        Self {
            state: s.state,
            variant: s.scope.projection,
            dataset: s.dataset,
            manifest: s.manifest,
        }
    }
}

impl From<CertifiedShardSet> for ScanSource {
    fn from(value: CertifiedShardSet) -> Self {
        let s = value.identity();
        Self {
            state: s.state,
            variant: s.variant,
            dataset: s.dataset,
            manifest: s.manifest,
        }
    }
}

/// A slot in a certified public quad scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot<'a> {
    /// One global dictionary rank.
    Term(NonZeroU64),
    /// Resolve a dictionary constant when its certified shard scan runs.
    Key(super::NativeTermKey<'a>),
    /// A repeated name requires exact rank equality. A graph variable excludes the default graph.
    Variable(&'a str),
    /// The default graph. Only permitted in the fourth position.
    DefaultGraph,
}

/// A scan in subject, predicate, object, graph order.
#[derive(Debug, Clone, Copy)]
pub struct Pattern<'a> {
    /// Certification of the selected layout.
    pub source: ScanSource,
    /// Constants and shared variables in global rank space.
    pub slots: [Slot<'a>; 4],
}

/// One VALUES row aligned to the four positions of its driving pattern.
/// A missing key leaves that slot unchanged, including UNDEF cells.
pub type Restrictions<'a> = [Option<super::NativeTermKey<'a>>; 4];

/// The initial scan with optional input mappings. Every bound cell
/// restricts a variable position. Keep all duplicates in input order.
#[derive(Debug, Clone, Copy)]
pub struct Driver<'a, 'v> {
    /// The source and variable names retained in the output.
    pub pattern: Pattern<'a>,
    /// No table means one unconstrained scan. An empty table yields no rows.
    pub values: Option<&'v [Restrictions<'a>]>,
}

/// A left-to-right step over verified solution mappings.
#[derive(Debug, Clone, Copy)]
pub enum Step<'a> {
    /// Read the right side once and keep every compatible pair.
    Join(Pattern<'a>),
    /// Substitute each outer mapping into the inner pattern and keep every compatible pair.
    Bind(Pattern<'a>),
    /// Require an inner witness for this mapping.
    Exists(Pattern<'a>),
    /// Require complete inner absence for this mapping.
    NotExists(Pattern<'a>),
    /// Retain the named variables. Preserve one solution per witness unless distinct.
    Project {
        /// Variable names to keep.
        variables: &'a [&'a str],
        /// Keep the first proof for each distinct projected mapping.
        distinct: bool,
    },
}

/// The input to one proof index, after applying the driver restriction
/// or outer substitution and before looking up dictionary keys.
#[derive(Debug)]
pub struct Request<'a> {
    /// Zero denotes the driver. Later steps follow plan order.
    pub step: usize,
    /// Subject, predicate, object and graph in the certified global space.
    pub slots: [Slot<'a>; 4],
    /// Members requested by [evaluate_shards], including withheld members.
    pub members: Vec<Partition>,
    /// Additional exact probes served by this consultation.
    pub reused: u64,
    /// Additional mappings sharing this incomplete consultation.
    pub shared_incomplete: u64,
}

/// One physical member in the set's partition order.
#[derive(Debug)]
pub struct Partition {
    /// Global fences in the set's declared order.
    pub interval: super::ShardInterval,
    /// Immutable member publication.
    pub publication: [u8; 32],
    /// Local manifest selected in the publication.
    pub manifest: [u8; 32],
}

impl StructuredError for Partition {
    thin_rust_error::error_visit! {
        @record self { interval, publication, manifest } => "gts-partition" {
            "interval" => Record(&self.interval),
            "publication" => Bytes(&self.publication),
            "manifest" => Bytes(&self.manifest)
        }
    }
}

impl StructuredError for super::NativeTermKey<'_> {
    thin_rust_error::error_visit! {
        Iri(text) => "gts-key-iri" { "iri" => Text(text) },
        Literal(text, form, qualifier) => "gts-key-literal" {
            "lexical" => Text(text), "form" => Unsigned(*form as u128), "qualifier" => Text(qualifier)
        },
        Blank(index) => "gts-key-blank" { "position" => Unsigned(u128::from(*index)) },
        Triple(depth, ranks) => "gts-key-triple" {
            "depth" => Unsigned(u128::from(depth.get())),
            "ranks" => List(ranks.iter().map(|rank| ErrorValue::Unsigned(u128::from(rank.get()))))
        }
    }
}

impl StructuredError for Slot<'_> {
    thin_rust_error::error_visit! {
        Term(rank) => "gts-slot-rank" { "rank" => Unsigned(u128::from(rank.get())) },
        Key(key) => "gts-slot-key" { "key" => Record(key) },
        Variable(name) => "gts-slot-variable" { "name" => Text(name) },
        DefaultGraph => "gts-slot-default" {}
    }
}

impl StructuredError for Request<'_> {
    thin_rust_error::error_visit! {
        @record self { step, slots, members, reused, shared_incomplete } => "gts-consultation-request" {
            "step" => Unsigned(self.step as u128),
            "slots" => List(self.slots.iter().map(|s| ErrorValue::Record(s))),
            "members" => List(self.members.iter().map(|m| ErrorValue::Record(m))),
            "reused" => Unsigned(u128::from(self.reused)),
            "shared_incomplete" => Unsigned(u128::from(self.shared_incomplete))
        }
    }
}

/// Result of consulting the selected descriptor policy before a quad scan.
#[derive(Debug)]
pub enum Probe<'a> {
    /// Use the unmodified core result.
    Core,
    /// A certified domain excluded a bound role after all required checks.
    Excluded(DomainExclusion<'a>, DescriptorRef),
    /// Required discovery could not read these deciding blocks.
    Missing(Vec<super::MissingSnapshotBlock>),
}

/// A bound rank absent from an independently certified domain.
#[derive(Clone, Copy, Debug)]
pub struct DomainExclusion<'a> {
    proof: &'a CertifiedPages,
    role: u64,
    rank: u64,
}

impl<'a> DomainExclusion<'a> {
    /// Check a subject (1) or object (2) against the complete domain.
    /// A present rank returns no exclusion.
    ///
    /// # Errors
    /// Returns a domain, transport or resource error if inspection fails.
    pub fn check(
        proof: &'a CertifiedPages,
        io: &mut SnapshotReader<impl SnapshotRangeInput>,
        root: &crate::v2::snapshot::DescriptorBlock,
        role: u64,
        rank: NonZeroU64,
        limit: usize,
    ) -> Result<Option<Self>, SnapshotError> {
        use crate::v2::snapshot::{PageFamily, PageFilter};
        if !matches!(proof.family(), PageFamily::Domains(..)) || !matches!(role, 1 | 2) {
            return Err(SnapshotError::Selector);
        }
        let rank = rank.get();
        let mut present = false;
        proof.visit(io, root, PageFilter::Domain(role, rank), limit, |_| {
            present = true;
            Ok(())
        })?;
        Ok((!present).then_some(Self { proof, role, rank }))
    }
}

/// A certified role-domain exclusion for one consultation.
#[derive(Debug)]
pub struct DomainProof {
    /// Scope of the authorized descriptor.
    pub scope: DescriptorScope,
    /// Actual descriptor location in this invocation.
    pub entry: DescriptorRef,
    /// Domain role, one for subject and two for object.
    pub role: u64,
    /// Absent global rank.
    pub rank: u64,
    /// Dictionary proofs for the resolved constants.
    pub verified: Vec<[u8; 32]>,
}

/// One primitive answer, retained with all deciding and missing block identities.
#[derive(Debug)]
pub enum Scan {
    /// One native layout.
    Native(NativeAnswer<[u64; 4]>),
    /// One shard set after translation to global ranks.
    Shards(ShardAnswer),
    /// Certified negative with page pins in the consultation's reads.
    Domain(Box<DomainProof>),
}

impl Scan {
    fn checked(
        &self,
        source: ScanSource,
    ) -> Result<(NativeAnswerGrade, &[[u64; 4]]), SnapshotError> {
        let (grade, rows, manifest, missing) = match self {
            Self::Domain(proof) => {
                if proof.scope.manifest != source.manifest
                    || proof.scope.state != source.state
                    || proof.scope.dataset != source.dataset
                    || proof.scope.variant != source.variant
                {
                    return Err(SnapshotError::Selector);
                }
                return Ok((NativeAnswerGrade::Absent, &[]));
            }
            Self::Native(a) => (
                a.grade,
                &a.rows,
                a.evidence.verified.first(),
                a.evidence.output_limited || !a.evidence.missing.is_empty(),
            ),
            Self::Shards(a) => (
                a.grade,
                &a.rows,
                a.verified.first(),
                a.output_limited || !a.missing.is_empty(),
            ),
        };
        if manifest != Some(&source.manifest) {
            return Err(SnapshotError::Selector);
        }
        if (grade == NativeAnswerGrade::Absent && !rows.is_empty())
            || (missing && matches!(grade, NativeAnswerGrade::Absent | NativeAnswerGrade::Exact))
        {
            return Err(SnapshotError::Structure);
        }
        Ok((grade, rows))
    }
}

/// A substitution with a proof. The proof lists zero-based consultations
/// in the order that established the mapping, including negative evidence.
#[derive(Debug)]
pub struct Witness<'a> {
    values: Vec<(&'a str, NonZeroU64)>,
    proof: Vec<usize>,
}

impl<'a> Witness<'a> {
    /// Variable names and global term ranks in name order.
    #[must_use]
    pub fn values(&self) -> &[(&'a str, NonZeroU64)] {
        &self.values
    }
    /// Consultations sufficient to verify this solution.
    #[must_use]
    pub fn proof(&self) -> &[usize] {
        &self.proof
    }

    fn lookup(&self, name: &str) -> Option<NonZeroU64> {
        self.values
            .iter()
            .find(|(key, _)| *key == name)
            .map(|&(_, t)| t)
    }

    fn compatible(&self, other: &Self) -> bool {
        other
            .values
            .iter()
            .all(|&(k, v)| self.lookup(k).is_none_or(|t| t == v))
    }

    fn combine(&self, other: &Self) -> Result<Self, SnapshotError> {
        let mut values = Vec::new();
        values.try_reserve_exact(self.values.len().saturating_add(other.values.len()))?;
        values.extend_from_slice(&self.values);
        values.extend(
            other
                .values
                .iter()
                .copied()
                .filter(|&(k, _)| self.lookup(k).is_none()),
        );
        values.sort_unstable_by_key(|&(k, _)| k);
        let mut proof = Vec::new();
        proof.try_reserve_exact(self.proof.len().saturating_add(other.proof.len()))?;
        proof.extend_from_slice(&self.proof);
        proof.extend_from_slice(&other.proof);
        Ok(Self { values, proof })
    }
}

impl<'a> Pattern<'a> {
    // A scan provider chooses its own physical order. A rank can
    // exclude pairs only when both actual inputs bind it in order.
    fn merge_key(self, left: &[Witness<'_>], right: &[Witness<'_>]) -> Option<&'a str> {
        self.slots.into_iter().find_map(|slot| {
            let Slot::Variable(name) = slot else {
                return None;
            };
            let ordered = |rows: &[Witness<'_>]| {
                // None sorts before every rank. A bound first row and
                // monotone keys therefore also prove total binding.
                rows.first().and_then(|row| row.lookup(name)).is_some()
                    && rows.iter().map(|row| row.lookup(name)).is_sorted()
            };
            (ordered(left) && ordered(right)).then_some(name)
        })
    }

    fn substitute(mut self, row: &Witness<'_>) -> Self {
        for slot in &mut self.slots {
            if let Slot::Variable(k) = *slot
                && let Some(t) = row.lookup(k)
            {
                *slot = Slot::Term(t);
            }
        }
        self
    }

    fn native(self) -> Result<NativePattern, SnapshotError> {
        let [s, p, o, g] = self.slots;
        if self.slots[..3].iter().any(|v| matches!(v, Slot::Key(_))) {
            return Err(SnapshotError::Structure);
        }
        Ok(NativePattern {
            slots: [s, p, o].map(|v| {
                if let Slot::Term(id) = v {
                    Some(id)
                } else {
                    None
                }
            }),
            graph: match g {
                Slot::DefaultGraph => NativeGraphScope::Default,
                Slot::Key(_) => return Err(SnapshotError::Structure),
                Slot::Term(id) => NativeGraphScope::Named(id),
                Slot::Variable(_) => NativeGraphScope::NamedOnly,
            },
        })
    }

    fn witness(self, row: [u64; 4], index: usize) -> Result<Option<Witness<'a>>, SnapshotError> {
        let mut out = Witness {
            values: Vec::new(),
            proof: Vec::new(),
        };
        for (slot, rank) in self.slots.into_iter().zip(row) {
            match slot {
                Slot::Variable(k) => {
                    let Some(term) = NonZeroU64::new(rank) else {
                        return Ok(None);
                    };
                    if let Some(held) = out.lookup(k) {
                        if held != term {
                            return Ok(None);
                        }
                    } else {
                        push(&mut out.values, (k, term))?;
                    }
                }
                Slot::DefaultGraph if rank != 0 => return Ok(None),
                Slot::Term(bound) if bound.get() != rank => return Ok(None),
                _ => {}
            }
        }
        out.values.sort_unstable_by_key(|&(k, _)| k);
        push(&mut out.proof, index)?;
        Ok(Some(out))
    }
}

/// A count and the completeness of the underlying expression.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Count {
    /// The complete count.
    Exact(usize),
    /// Only this many witnesses have been established.
    LowerBound(usize),
}

/// Why a compound operation stopped before producing a result.
#[derive(Debug)]
pub enum Refusal {
    /// This step requested a different projection. Its scan was never read.
    Binding,
    /// The indicated consultation did not support its requested order.
    Unsupported(usize),
    /// This consultation failed. No result survives a consulted failure.
    Failed(usize, SnapshotError),
    /// The operation exceeded its bounds or encountered an invalid pattern.
    Evaluation(SnapshotError),
}

thin_rust_error::variant_from!(Refusal { Evaluation(SnapshotError) });

impl core::fmt::Display for Refusal {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Binding => f.write_str("snapshot scan bindings disagree"),
            Self::Unsupported(index) => write!(
                f,
                "snapshot scan {index} does not support the requested order"
            ),
            Self::Failed(index, cause) => {
                write!(f, "snapshot scan {index} failed: {cause}")
            }
            Self::Evaluation(cause) => cause.fmt(f),
        }
    }
}

purrdf_lex::error_source!(Refusal => {
    Self::Failed(_, cause) | Self::Evaluation(cause) => cause,
});

impl StructuredError for Refusal {
    thin_rust_error::error_visit! {
        Binding => "gts-snapshot-query-binding" {},
        Unsupported(index) => "gts-snapshot-query-order" { "scan" => Unsigned(*index as u128) },
        Failed(index, cause) => "gts-snapshot-query-scan" {
            "scan" => Unsigned(*index as u128), "cause" => Cause(cause)
        },
        Evaluation(cause) => "gts-snapshot-query-evaluation" { "cause" => Cause(cause) },
    }
}

/// A failed shard query and the ranges attempted before it stopped.
#[derive(Debug)]
pub struct ShardFailure {
    /// The original refusal, including the consultation index on a scan failure.
    pub cause: Refusal,
    /// All attempts in order. Empty when the failure precedes the first read.
    pub reads: Vec<SnapshotRead>,
}

impl From<SnapshotError> for ShardFailure {
    fn from(error: SnapshotError) -> Self {
        Self {
            cause: error.into(),
            reads: Vec::new(),
        }
    }
}

impl core::fmt::Display for ShardFailure {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.cause.fmt(f)
    }
}

impl std::error::Error for ShardFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.cause)
    }
}

impl StructuredError for ShardFailure {
    thin_rust_error::error_visit! {
        @record self {cause, reads} => "gts-snapshot-query-physical" {
            "cause" => Cause(&self.cause),
            "reads" => List(self.reads.iter().map(|read| ErrorValue::Record(read)))
        }
    }
}

/// The observed bag and transcript for a sequence of certified scans.
#[derive(Debug)]
pub struct Solutions<'a> {
    rows: Vec<Witness<'a>>,
    undecided: Vec<Witness<'a>>,
    complete: bool,
    deciding: Vec<usize>,
    scans: Vec<Scan>,
    requests: Vec<Request<'a>>,
    reads: Vec<SnapshotRead>,
    manifest: Option<SnapshotLocation>,
    candidate_pairs: usize,
}

impl<'a> Solutions<'a> {
    /// Established solutions, including the verified portion of a partial answer.
    #[must_use]
    pub fn rows(&self) -> &[Witness<'a>] {
        &self.rows
    }
    /// Outer mappings left undecided by existence filters, in plan order.
    /// A complete empty join discharges all earlier uncertainty.
    #[must_use]
    pub fn undecided(&self) -> &[Witness<'a>] {
        &self.undecided
    }
    /// Every consulted primitive in order, including partial scans.
    #[must_use]
    pub fn scans(&self) -> &[Scan] {
        &self.scans
    }
    /// Requests in scan order. Proof indices select both a request and its answer.
    #[must_use]
    pub fn requests(&self) -> &[Request<'a>] {
        &self.requests
    }
    /// Ordered range attempts from [evaluate_shards], keyed by proof index.
    #[must_use]
    pub fn reads(&self) -> &[SnapshotRead] {
        &self.reads
    }

    /// Discard unpublished rows on a result construction error and attach
    /// the attempted ranges to the refusal without allocating.
    #[must_use]
    pub fn refuse(self, cause: SnapshotError) -> ShardFailure {
        ShardFailure {
            cause: cause.into(),
            reads: self.reads,
        }
    }

    /// Previously verified global manifest used by [evaluate_shards].
    #[must_use]
    pub const fn manifest(&self) -> Option<SnapshotLocation> {
        self.manifest
    }
    /// Pairs checked for full compatibility across all independent joins.
    /// Rank comparisons that skip disjoint runs consume no pair allowance.
    #[must_use]
    pub const fn candidate_pairs(&self) -> usize {
        self.candidate_pairs
    }
    /// Proof of the complete bag. A partial answer has no such proof.
    #[must_use]
    pub fn deciding(&self) -> Option<&[usize]> {
        self.complete.then_some(&self.deciding)
    }
    /// A positive witness suffices even when other solutions are missing.
    /// Return no truth value for an empty partial result.
    #[must_use]
    pub fn ask(&self) -> Option<(bool, &[usize])> {
        if let Some(row) = self.rows.first() {
            Some((true, row.proof()))
        } else {
            self.deciding().map(|proof| (false, proof))
        }
    }
    /// Count the result bag after any projection or distinct step.
    #[must_use]
    pub const fn count(&self) -> Count {
        if self.complete {
            Count::Exact(self.rows.len())
        } else {
            Count::LowerBound(self.rows.len())
        }
    }
}

/// Caller bounds for intermediate and final results. Transport and decoding
/// limits remain the responsibility of the scan provider.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Maximum rows in any primitive, intermediate bag or retained undecided bag.
    pub rows: usize,
    /// Cumulative number of primitive consultations.
    pub scans: usize,
    /// Cumulative number of candidate pairs tested by independent joins.
    pub pairs: usize,
}

struct Operator<'a, 'work, F> {
    source: ScanSource,
    limits: Limits,
    reused: &'work mut u64,
    read: F,
    output: Solutions<'a>,
}

impl<'a, F> Operator<'a, '_, F>
where
    F: FnMut(usize, Pattern<'a>, &mut Vec<Partition>) -> Result<Scan, SnapshotError>,
{
    fn reuse(&mut self, index: usize, complete: bool) {
        if complete && matches!(self.output.scans[index], Scan::Shards(_)) {
            *self.reused = self.reused.saturating_add(1);
        }
        let request = &mut self.output.requests[index];
        let counter = if complete {
            &mut request.reused
        } else {
            &mut request.shared_incomplete
        };
        *counter = counter.saturating_add(1);
    }

    fn scan(
        &mut self,
        step: usize,
        pattern: &Pattern<'a>,
        existence_only: bool,
        restrictions: Option<&Restrictions<'a>>,
    ) -> Result<(bool, Vec<Witness<'a>>), Refusal> {
        let source = pattern.source;
        if self.source.state != source.state
            || self.source.variant != source.variant
            || self.source.dataset != source.dataset
        {
            return Err(Refusal::Binding);
        }
        let index = self.output.scans.len();
        if index == self.limits.scans {
            return Err(SnapshotError::Capacity.into());
        }
        if pattern.slots[..3].contains(&Slot::DefaultGraph) {
            return Err(SnapshotError::Structure.into());
        }
        let mut request = *pattern;
        if let Some(keys) = restrictions {
            for (slot, key) in request.slots.iter_mut().zip(keys) {
                if let Some(key) = key {
                    if !matches!(slot, Slot::Variable(_)) {
                        return Err(SnapshotError::Structure.into());
                    }
                    *slot = Slot::Key(*key);
                }
            }
        }
        let mut members = Vec::new();
        let answer =
            (self.read)(step, request, &mut members).map_err(|e| Refusal::Failed(index, e))?;
        let (grade, rows) = answer
            .checked(source)
            .map_err(|e| Refusal::Failed(index, e))?;
        if grade == NativeAnswerGrade::UnsupportedOrder {
            return Err(Refusal::Unsupported(index));
        }
        if rows.len() > self.limits.rows {
            return Err(SnapshotError::Capacity.into());
        }
        let mut observed = Vec::new();
        for &row in rows {
            if let Some(solution) = pattern.witness(row, index)? {
                push(&mut observed, solution).map_err(SnapshotError::from)?;
                if existence_only {
                    break;
                }
            }
        }
        push(
            &mut self.output.requests,
            Request {
                step,
                slots: request.slots,
                members,
                reused: 0,
                shared_incomplete: 0,
            },
        )
        .map_err(SnapshotError::from)?;
        push(&mut self.output.scans, answer).map_err(SnapshotError::from)?;
        push(&mut self.output.deciding, index).map_err(SnapshotError::from)?;
        Ok((grade != NativeAnswerGrade::Incomplete, observed))
    }

    fn drive(&mut self, driver: &Driver<'a, '_>) -> Result<(), Refusal> {
        let Some(values) = driver.values else {
            (self.output.complete, self.output.rows) =
                self.scan(0, &driver.pattern, false, None)?;
            return Ok(());
        };
        if values.len() > self.limits.rows {
            return Err(SnapshotError::ValuesLimit {
                attempted: values.len(),
                limit: self.limits.rows,
            }
            .into());
        }
        self.output.complete = true;
        let mut runs = crate::FastMap::<_, (core::ops::Range<usize>, usize, bool)>::default();
        for keys in values {
            if let Some((run, index, complete)) = runs.get(keys) {
                self.reuse(*index, *complete);
                for index in run.clone() {
                    let row = &self.output.rows[index];
                    let mut values = Vec::new();
                    values
                        .try_reserve_exact(row.values.len())
                        .map_err(SnapshotError::from)?;
                    values.extend_from_slice(&row.values);
                    let mut proof = Vec::new();
                    proof
                        .try_reserve_exact(row.proof.len())
                        .map_err(SnapshotError::from)?;
                    proof.extend_from_slice(&row.proof);
                    self.emit(Witness { values, proof })?;
                }
            } else {
                let start = self.output.rows.len();
                let index = self.output.scans.len();
                let (complete, rows) = self.scan(0, &driver.pattern, false, Some(keys))?;
                self.output.complete &= complete;
                for row in rows {
                    self.emit(row)?;
                }
                runs.try_reserve(1).map_err(SnapshotError::from)?;
                runs.insert(*keys, (start..self.output.rows.len(), index, complete));
            }
        }
        Ok(())
    }

    fn emit(&mut self, row: Witness<'a>) -> Result<(), SnapshotError> {
        if self.output.rows.len() == self.limits.rows {
            return Err(SnapshotError::Capacity);
        }
        Ok(push(&mut self.output.rows, row)?)
    }

    fn join(&mut self, step: usize, right: &Pattern<'a>) -> Result<(), Refusal> {
        let (complete, rows) = self.scan(step, right, false, None)?;
        let left = core::mem::take(&mut self.output.rows);
        if complete && rows.is_empty() {
            self.output.complete = true;
            self.output.undecided.clear();
            self.output.deciding.clear();
            push(&mut self.output.deciding, self.output.scans.len() - 1)
                .map_err(SnapshotError::from)?;
            return Ok(());
        }
        self.output.complete &= complete;
        let key = right.merge_key(&left, &rows);
        let mut run = 0..rows.len();
        let mut previous = None;
        for outer in left {
            if let Some(name) = key {
                let rank = outer.lookup(name);
                if rank != previous {
                    use purrdf_core::gallop::run_end;
                    let start = run_end(&rows, run.start, |row| row.lookup(name) < rank);
                    let end = run_end(&rows, start, |row| row.lookup(name) == rank);
                    run = start..end;
                    previous = rank;
                }
            }
            // Replay the full run for every equal outer mapping. Other
            // shared variables still require exact compatibility.
            self.output.candidate_pairs = self
                .output
                .candidate_pairs
                .checked_add(run.len())
                .filter(|&pairs| pairs <= self.limits.pairs)
                .ok_or(SnapshotError::Capacity)?;
            for inner in &rows[run.clone()] {
                if outer.compatible(inner) {
                    self.emit(outer.combine(inner)?)?;
                }
            }
        }
        Ok(())
    }

    fn correlate(
        &mut self,
        step: usize,
        mode: &Step<'a>,
        inner: &Pattern<'a>,
    ) -> Result<(), Refusal> {
        // QS-17. One step fixes the source, manifest and variable names.
        // Only substituted ranks can change, including the graph rank.
        // Keep the first consultation in driver order, even if incomplete.
        let binding = matches!(mode, Step::Bind(_));
        let mut probes = crate::FastMap::default();
        for mut outer in core::mem::take(&mut self.output.rows) {
            let pattern = inner.substitute(&outer);
            let key = pattern.slots.map(|slot| match slot {
                Slot::Term(t) => Some(t),
                _ => None,
            });
            let (index, complete, rows) = if let Some(probe) = probes.get(&key) {
                let (index, complete, _) = probe;
                self.reuse(*index, *complete);
                probe
            } else {
                let index = self.output.scans.len();
                let (complete, rows) = self.scan(step, &pattern, !binding, None)?;
                probes.try_reserve(1).map_err(SnapshotError::from)?;
                probes.entry(key).or_insert((index, complete, rows))
            };
            if binding {
                self.output.complete &= *complete;
                for row in rows {
                    self.emit(outer.combine(row)?)?;
                }
            } else if rows.is_empty() && !*complete {
                if self.output.undecided.len() == self.limits.rows {
                    return Err(SnapshotError::Capacity.into());
                }
                self.output.complete = false;
                push(&mut outer.proof, *index).map_err(SnapshotError::from)?;
                push(&mut self.output.undecided, outer).map_err(SnapshotError::from)?;
            } else if rows.is_empty() == matches!(mode, Step::NotExists(_)) {
                // The inner consultation supplies either one positive witness or
                // complete absence. Do not project its private variables.
                push(&mut outer.proof, *index).map_err(SnapshotError::from)?;
                self.emit(outer)?;
            }
        }
        Ok(())
    }
}

impl Solutions<'_> {
    /// Keep the requested bindings and each retained witness proof.
    ///
    /// # Errors
    /// Returns an allocation refusal before changing the bag if the
    /// distinct projection cannot reserve its scratch storage.
    pub fn project(&mut self, vars: &[&str], distinct: bool) -> Result<(), SnapshotError> {
        let mut seen = crate::FastSet::default();
        let mut keep = Vec::new();
        if distinct {
            seen.try_reserve(self.rows.len())?;
            keep.try_reserve_exact(self.rows.len())?;
        }
        for row in &mut self.rows {
            row.values.retain(|(key, _)| vars.contains(key));
            if distinct {
                keep.push(seen.insert(&row.values));
            }
        }
        if distinct {
            drop(seen);
            let mut flags = keep.into_iter();
            self.rows.retain(|_| flags.next() == Some(true));
        }
        Ok(())
    }
}

/// Use global ranks for constants. [`Slot::Key`] requires [`evaluate_shards`].
/// Evaluate a public snapshot query in plan order. The first scan is step
/// zero. Later steps are numbered from one, including projections. Supply
/// a certified native scan or global shard scan for the requested pattern
/// and the corresponding step's manifest. Keep the same physical limits
/// throughout. Each correlated step consults each distinct substituted
/// pattern once, in first occurrence order. Equal substitutions share
/// one proof index and retain every outer mapping. A deciding empty operand
/// prevents later requests.
///
/// # Errors
/// Returns a binding refusal before reading a mismatched projection. Reports
/// consulted failures and unsupported orders with their consultation index.
/// Returns an evaluation refusal on an invalid slot, exhausted limit or
/// allocation failure. No partial bag survives a refusal.
pub fn evaluate<'a>(
    first: Pattern<'a>,
    steps: &[Step<'a>],
    limits: Limits,
    mut read: impl FnMut(usize, NativePattern) -> Result<Scan, SnapshotError>,
) -> Result<Solutions<'a>, Refusal> {
    compose(
        &Driver {
            pattern: first,
            values: None,
        },
        steps,
        limits,
        &mut 0,
        |step, p, _| read(step, p.native()?),
    )
}

fn compose<'a>(
    first: &Driver<'a, '_>,
    steps: &[Step<'a>],
    limits: Limits,
    reused: &mut u64,
    read: impl FnMut(usize, Pattern<'a>, &mut Vec<Partition>) -> Result<Scan, SnapshotError>,
) -> Result<Solutions<'a>, Refusal> {
    let mut op = Operator {
        source: first.pattern.source,
        limits,
        reused,
        read,
        output: Solutions {
            rows: Vec::new(),
            scans: Vec::new(),
            candidate_pairs: 0,
            requests: Vec::new(),
            reads: Vec::new(),
            manifest: None,
            undecided: Vec::new(),
            deciding: Vec::new(),
            complete: false,
        },
    };
    op.drive(first)?;
    for (index, step) in steps.iter().enumerate() {
        if op.output.complete && op.output.rows.is_empty() {
            break;
        }
        match step {
            Step::Join(right) => op.join(index + 1, right)?,
            Step::Bind(inner) | Step::Exists(inner) | Step::NotExists(inner) => {
                op.correlate(index + 1, step, inner)?;
            }
            Step::Project {
                variables,
                distinct,
            } => op.output.project(variables, *distinct)?,
        }
    }
    Ok(op.output)
}

fn domain_proof(
    native: NativePattern,
    exclusion: DomainExclusion<'_>,
    entry: DescriptorRef,
    verified: Vec<[u8; 32]>,
    reads: &[SnapshotRead],
) -> Result<Scan, SnapshotError> {
    let DomainExclusion { proof, role, rank } = exclusion;
    let scope = proof.scope();
    let graph = match native.graph {
        NativeGraphScope::Default => 0,
        NativeGraphScope::Named(rank) => rank.get(),
        _ => return Err(SnapshotError::Selector),
    };
    let predicate = native.slots[1].ok_or(SnapshotError::Selector)?.get();
    let bound = match role {
        1 => native.slots[0],
        2 => native.slots[2],
        _ => return Err(SnapshotError::Selector),
    };
    if bound.map(NonZeroU64::get) != Some(rank)
        || proof.family() != crate::v2::snapshot::PageFamily::Domains(graph, predicate)
        || !proof.entry().descriptor.same_claim(entry)
        || scope.audience != 1
        || !reads
            .iter()
            .any(|read| read.verified && read.expected == Some(entry.payload))
    {
        return Err(SnapshotError::Selector);
    }
    Ok(Scan::Domain(purrdf_lex::allocation::try_boxed(
        DomainProof {
            scope,
            entry,
            role,
            rank,
            verified,
        },
    )?))
}

/// Physical work for the quad probes in one strict shard query.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct ShardScanEvidence {
    /// Core scans started, including individual value candidate checks.
    pub started: u64,
    /// Real rows returned by core scans, including rows of incomplete scans.
    pub rows: u64,
    /// Exact probes served from a previously completed probe in this operation.
    pub reused: u64,
    /// Asserted subject cursors opened for ordered joins, including replays.
    pub ordered: u64,
}

impl StructuredError for ShardScanEvidence {
    thin_rust_error::error_visit! {
        @record self { started, rows, reused, ordered } => "gts-shard-query-scans" {
            "started" => Unsigned(u128::from(self.started)),
            "rows" => Unsigned(u128::from(self.rows)),
            "reused" => Unsigned(u128::from(self.reused)),
            "ordered" => Unsigned(u128::from(self.ordered)),
        }
    }
}

/// Compose certified shard scans with dictionary constants. Each consultation
/// resolves only its own keys, retaining the deciding dictionary blocks in
/// the scan proof. Use the supplied reader for the set and all its members.
/// The reader request ceiling separately bounds recorded logical ranges,
/// including cache hits, and physical callbacks. Only report a domain
/// exclusion after certified inspection and the final descriptor decision.
/// Run the selected descriptor policy on the resolved pattern. A missing
/// dictionary rank still requires mandatory discovery with no pattern.
/// Accumulate core scan work in `evidence` even when composition fails.
///
/// # Errors
/// Returns a selection, order, resource, or consulted read failure. Missing
/// blocks and missing members retain their separate evidence in the transcript.
#[allow(
    clippy::too_many_arguments,
    reason = "member resolution and descriptor discovery share one reader"
)]
#[allow(
    clippy::result_large_err,
    reason = "the refusal and transcript must survive an allocation failure and fit inside the success result"
)]
pub fn evaluate_shards<'a, 'p, R: SnapshotRangeInput, T: SnapshotRangeInput>(
    first: Driver<'a, '_>,
    steps: &[Step<'a>],
    limits: Limits,
    set: &super::NativeShardSet,
    trust: &CertifiedShardSet,
    reader: &mut SnapshotReader<R>,
    evidence: &mut ShardScanEvidence,
    mut plan: impl FnMut(
        &mut SnapshotReader<R>,
        Option<NativePattern>,
    ) -> Result<Probe<'p>, SnapshotError>,
    mut resolve: impl FnMut(&super::ShardMember) -> Result<Option<(u64, T)>, SnapshotError>,
) -> Result<Solutions<'a>, ShardFailure> {
    use super::{QuadOrder, ScanEvidence};
    let dictionary = set.dictionary(trust)?;
    if first.pattern.source != ScanSource::from(*trust) {
        return Err(ShardFailure {
            cause: Refusal::Binding,
            reads: Vec::new(),
        });
    }
    reader.transcript = Some(crate::v2::snapshot::transport::Transcript {
        publication: set.identity().publication,
        max_ranges: reader.limits.requests,
        consultation: 0,
        reads: Vec::new(),
    });
    let mut next = 0;
    let read = |_: usize, mut pattern: Pattern<'a>, members: &mut Vec<Partition>| {
        reader
            .transcript
            .as_mut()
            .ok_or(SnapshotError::Structure)?
            .consultation = next;
        next += 1;
        if pattern.source != ScanSource::from(*trust) {
            return Err(SnapshotError::Selector);
        }
        let mut keys = ScanEvidence::default();
        let mut unresolved = None;
        for slot in &mut pattern.slots {
            let Slot::Key(key) = *slot else { continue };
            let answer = dictionary.term_rank(reader, key)?;
            keys.append(answer.evidence)?;
            if keys.output_limited {
                return Err(SnapshotError::Capacity);
            }
            let Some(&rank) = answer.rows.first().filter(|_| keys.missing.is_empty()) else {
                unresolved = Some(answer.grade);
                break;
            };
            *slot = Slot::Term(NonZeroU64::new(rank).ok_or(SnapshotError::Structure)?);
        }
        let resolved = if unresolved.is_none() {
            Some(pattern.native()?)
        } else {
            None
        };
        let before_pages = reader
            .transcript
            .as_ref()
            .ok_or(SnapshotError::Structure)?
            .reads
            .len();
        match plan(reader, resolved)? {
            Probe::Core => {}
            Probe::Missing(missing) => {
                if missing.is_empty() {
                    return Err(SnapshotError::Structure);
                }
                if keys.verified.is_empty() {
                    push(&mut keys.verified, set.identity().manifest)?;
                }
                keys.missing.try_reserve(missing.len())?;
                keys.missing.extend(missing);
                unresolved = Some(NativeAnswerGrade::Incomplete);
            }
            Probe::Excluded(exclusion, entry) => {
                let trace = reader.transcript.as_ref().ok_or(SnapshotError::Structure)?;
                return domain_proof(
                    resolved.ok_or(SnapshotError::Selector)?,
                    exclusion,
                    entry,
                    keys.verified,
                    &trace.reads[before_pages..],
                );
            }
        }
        if let Some(grade) = unresolved {
            return Ok(Scan::Native(NativeAnswer {
                grade,
                rows: Vec::new(),
                evidence: keys,
            }));
        }
        let pattern = resolved.ok_or(SnapshotError::Structure)?;
        evidence.started = evidence.started.saturating_add(1);
        let mut answer = set.scan(
            reader,
            trust,
            pattern,
            QuadOrder::Spog,
            limits.rows,
            |member| {
                push(
                    members,
                    Partition {
                        interval: member.interval,
                        publication: member.publication,
                        manifest: member.manifest,
                    },
                )?;
                resolve(member)
            },
        )?;
        evidence.rows = evidence.rows.saturating_add(answer.rows.len() as u64);
        if answer.output_limited {
            return Err(SnapshotError::Capacity);
        }
        answer
            .verified
            .try_reserve(keys.verified.len().saturating_sub(1))?;
        answer.verified.extend(keys.verified.into_iter().skip(1));
        Ok(Scan::Shards(answer))
    };
    let answer = compose(&first, steps, limits, &mut evidence.reused, read);
    let trace = reader.transcript.take().ok_or(SnapshotError::Structure)?;
    match answer {
        Ok(mut output) => {
            output.reads = trace.reads;
            output.manifest = Some(set.manifest);
            Ok(output)
        }
        Err(cause) => Err(ShardFailure {
            cause,
            reads: trace.reads,
        }),
    }
}

impl StructuredError for Witness<'_> {
    thin_rust_error::error_visit! {
        @record self { values, proof } => "gts-solution" {
            "variables" => List(self.values.iter().map(|(name, _)| ErrorValue::Text(name))),
            "ranks" => List(self.values.iter().map(|(_, rank)| ErrorValue::Unsigned(u128::from(rank.get())))),
            "proof" => List(self.proof.iter().map(|&index| ErrorValue::Unsigned(index as u128)))
        }
    }
}

impl StructuredError for Scan {
    thin_rust_error::error_visit! {
        Domain(proof) => "gts-domain-exclusion" {
            "complete" => Boolean(true),
            "kind" => Unsigned(u128::from(proof.entry.kind)),
            "revision" => Unsigned(u128::from(proof.entry.revision)),
            "coverage" => Unsigned(u128::from(proof.entry.coverage)),
            "payload" => Record(&proof.entry.payload),
            "audience" => Unsigned(u128::from(proof.scope.audience)),
            "state" => Bytes(&proof.scope.state),
            "projection" => Code(match proof.scope.variant {ProjectionVariant::Visible => "visible", ProjectionVariant::Whole => "whole"}),
            "dataset" => Bytes(&proof.scope.dataset),
            "manifest" => Bytes(&proof.scope.manifest),
            "role" => Unsigned(u128::from(proof.role)),
            "rank" => Unsigned(u128::from(proof.rank)),
            "verified" => List(proof.verified.iter().map(|digest| ErrorValue::Bytes(digest)))
        },
        Native(a) => "gts-native-consultation" {
            "complete" => Boolean(a.grade != NativeAnswerGrade::Incomplete),
            "verified" => List(a.evidence.verified.iter().map(|digest| ErrorValue::Bytes(digest))),
            "missing" => List(a.evidence.missing.iter().map(|m| ErrorValue::Record(m))),
            "rows" => List(a.rows.as_flattened().iter().map(|&rank| ErrorValue::Unsigned(u128::from(rank))))
        },
        Shards(a) => "gts-shard-consultation" {
            "complete" => Boolean(a.grade != NativeAnswerGrade::Incomplete),
            "verified" => List(a.verified.iter().map(|digest| ErrorValue::Bytes(digest))),
            "missing" => List(a.missing.iter().map(|m| ErrorValue::Record(m))),
            "rows" => List(a.rows.as_flattened().iter().map(|&rank| ErrorValue::Unsigned(u128::from(rank))))
        }
    }
}

impl StructuredError for Solutions<'_> {
    thin_rust_error::error_visit! {
        @record self { rows, undecided, complete, deciding, scans, candidate_pairs, requests, reads, manifest } => "gts-solution-bag" {
            "complete" => Boolean(self.complete),
            "rows" => List(self.rows.iter().map(|r| ErrorValue::Record(r))),
            "undecided" => List(self.undecided.iter().map(|r| ErrorValue::Record(r))),
            "deciding" => List(self.deciding().unwrap_or_default().iter().map(|&index| ErrorValue::Unsigned(index as u128))),
            "manifest" => Value(self.manifest.as_ref().map_or(ErrorValue::Absent, |pin| ErrorValue::Record(pin))),
            "reads" => List(self.reads.iter().map(|r| ErrorValue::Record(r))),
            "requests" => List(self.requests.iter().map(|r| ErrorValue::Record(r))),
            "scans" => List(self.scans.iter().map(|s| ErrorValue::Record(s))),
            "candidate_pairs" => Unsigned(self.candidate_pairs as u128)
        }
    }
}
