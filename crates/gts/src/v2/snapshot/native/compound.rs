// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P10 §7 composition of public, independently certified native scans.
//! Both layouts rank the complete projection in §8.2 term order. Only
//! the global ranks of a shard set share this order with a native layout.

use super::{
    CertifiedShardSet, NativeAnswer, NativeAnswerGrade, NativeGraphScope, NativePattern,
    ShardAnswer,
};
use crate::v2::fields::push;
use crate::v2::snapshot::{AcceptedSnapshot, ProjectionVariant, SnapshotError};
use core::num::NonZeroU64;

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

/// One primitive answer, retained with all deciding and missing block identities.
#[derive(Debug)]
pub enum Scan {
    /// One native layout.
    Native(NativeAnswer<[u64; 4]>),
    /// One shard set after translation to global ranks.
    Shards(ShardAnswer),
}

impl Scan {
    fn checked(
        &self,
        source: ScanSource,
    ) -> Result<(NativeAnswerGrade, &[[u64; 4]]), SnapshotError> {
        let (grade, rows, manifest, missing) = match self {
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
        if [s, p, o].contains(&Slot::DefaultGraph) {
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

purrdf_lex::variant_from!(Refusal { Evaluation(SnapshotError) });

impl core::fmt::Display for Refusal {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Binding => f.write_str("snapshot scan bindings disagree"),
            Self::Unsupported(index) => write!(
                f,
                "snapshot scan {index} does not support the requested order"
            ),
            Self::Failed(index, cause) => write!(f, "snapshot scan {index} failed: {cause}"),
            Self::Evaluation(cause) => cause.fmt(f),
        }
    }
}

purrdf_lex::error_source!(Refusal => {
    Self::Failed(_, cause) | Self::Evaluation(cause) => cause,
});

impl purrdf_hash::error::StructuredError for Refusal {
    purrdf_hash::error_visit! {
        Binding => "gts-snapshot-query-binding" {},
        Unsupported(index) => "gts-snapshot-query-order" { "scan" => Unsigned(*index as u128) },
        Failed(index, cause) => "gts-snapshot-query-scan" {
            "scan" => Unsigned(*index as u128), "cause" => Cause(cause)
        },
        Evaluation(cause) => "gts-snapshot-query-evaluation" { "cause" => Cause(cause) },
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

struct Operator<'a, F> {
    source: ScanSource,
    limits: Limits,
    read: F,
    output: Solutions<'a>,
}

impl<'a, F> Operator<'a, F>
where
    F: FnMut(usize, NativePattern) -> Result<Scan, SnapshotError>,
{
    fn scan(
        &mut self,
        step: usize,
        pattern: Pattern<'a>,
        existence_only: bool,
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
        let request = pattern.native()?;
        let answer = (self.read)(step, request).map_err(|e| Refusal::Failed(index, e))?;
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
        push(&mut self.output.scans, answer).map_err(SnapshotError::from)?;
        push(&mut self.output.deciding, index).map_err(SnapshotError::from)?;
        Ok((grade != NativeAnswerGrade::Incomplete, observed))
    }

    fn emit(&mut self, row: Witness<'a>) -> Result<(), SnapshotError> {
        if self.output.rows.len() == self.limits.rows {
            return Err(SnapshotError::Capacity);
        }
        Ok(push(&mut self.output.rows, row)?)
    }

    fn join(&mut self, step: usize, right: Pattern<'a>) -> Result<(), Refusal> {
        let (complete, rows) = self.scan(step, right, false)?;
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
        mode: Step<'a>,
        inner: Pattern<'a>,
    ) -> Result<(), Refusal> {
        // QS-17. One step fixes the source, manifest and variable names.
        // Only substituted ranks can change, including the graph rank.
        // Keep the first consultation in driver order, even if incomplete.
        let binding = matches!(mode, Step::Bind(_));
        let mut probes = crate::FastMap::default();
        for mut outer in core::mem::take(&mut self.output.rows) {
            let pattern = inner.substitute(&outer);
            let key = pattern.native()?.ranks();
            let (index, complete, rows) = if let Some(probe) = probes.get(&key) {
                probe
            } else {
                let index = self.output.scans.len();
                let (complete, rows) = self.scan(step, pattern, !binding)?;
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
    fn project(&mut self, vars: &[&str], distinct: bool) -> Result<(), SnapshotError> {
        for row in &mut self.rows {
            row.values.retain(|(key, _)| vars.contains(key));
        }
        if distinct {
            let mut seen = crate::FastSet::default();
            seen.try_reserve(self.rows.len())?;
            let mut keep = Vec::new();
            keep.try_reserve_exact(self.rows.len())?;
            for row in &self.rows {
                keep.push(seen.insert(&row.values));
            }
            drop(seen);
            let mut flags = keep.into_iter();
            self.rows.retain(|_| flags.next() == Some(true));
        }
        Ok(())
    }
}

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
    read: impl FnMut(usize, NativePattern) -> Result<Scan, SnapshotError>,
) -> Result<Solutions<'a>, Refusal> {
    let mut op = Operator {
        source: first.source,
        limits,
        read,
        output: Solutions {
            rows: Vec::new(),
            scans: Vec::new(),
            candidate_pairs: 0,
            undecided: Vec::new(),
            deciding: Vec::new(),
            complete: false,
        },
    };
    (op.output.complete, op.output.rows) = op.scan(0, first, false)?;
    for (index, &step) in steps.iter().enumerate() {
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
            } => op.output.project(variables, distinct)?,
        }
    }
    Ok(op.output)
}
