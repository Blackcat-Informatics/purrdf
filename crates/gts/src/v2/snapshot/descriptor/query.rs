// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P10 QS-13 through QS-15. Combine verified core rows with descriptor
//! evidence without granting a descriptor authority to manufacture a row.

use super::{
    CatalogCertificate, DescriptorBlock, DescriptorEntry, DescriptorLimits, DescriptorRef,
    DescriptorScope, SnapshotError, SnapshotLocation, SnapshotRangeInput, SnapshotReader,
    SnapshotSelection,
};
use crate::v2::snapshot::native::{NativeAnswer, NativeAnswerGrade, ShardAnswer};

/// The query class selects one required-class bit in the manifest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum QueryClass {
    /// A scan over quad slots.
    Pattern = 1,
    /// Label or prefix lookup.
    Label = 2,
    /// Token lookup.
    Text = 3,
    /// Count distinct quads in the selected scope.
    Count = 4,
    /// Graph inventory or summary.
    Summary = 5,
    /// Existence of a matching row.
    Exists = 6,
}

impl QueryClass {
    const fn mask(self) -> u64 {
        1 << (self as u8 - 1)
    }
}

/// Which descriptor evidence to acquire for a core scan.
#[derive(Clone, Copy, Debug)]
pub enum DescriptorInvocation<'a> {
    /// Retain only the core evidence. No descriptor is consulted.
    CoreOnly,
    /// Inspect selected advisory entries. Skip required entries entirely.
    Accelerator(&'a [DescriptorEntry]),
    /// Discover all deciding entries under the manifest and catalog pins.
    Required {
        /// Caller bounds for discovery and certification.
        limits: DescriptorLimits,
        /// Reusable local proof, if held.
        certificate: Option<&'a CatalogCertificate>,
    },
}

/// The result of inspecting one located payload for the requested query.
/// A successful inspection checks the grammar, payload pin and selected
/// binding. Only supply a scope after independently verifying or authenticating
/// the stated coverage law for this query.
#[derive(Clone, Copy, Debug)]
pub enum DescriptorInspection {
    /// The reader lacks the revision, table value or coverage law.
    Unsupported,
    /// The entry or release card belongs to another selection.
    Binding,
    /// The payload is malformed or its digest fails.
    Payload,
    /// A deciding range was unavailable. Preserve the requested identity.
    Withheld(SnapshotLocation),
    /// The caller's limits prevented reading this payload or detail.
    Capacity(SnapshotLocation),
    /// The payload supplies only estimates or unverified candidates.
    Advisory,
    /// A proposed witness has no independent coverage evidence.
    UnverifiedWitness,
    /// Verified candidates may guide a scan. They cannot supply extra rows.
    Candidates(DescriptorScope),
    /// Independent proof that no row in the queried extent matches.
    Exclusion(DescriptorScope),
    /// A certified interval for this distinct-quad count. For a subset
    /// supply zero as the lower endpoint unless independently established.
    CountInterval(DescriptorScope, u64, u64),
}

/// How one inspected descriptor affected this invocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DescriptorFinding {
    /// An unsupported revision or table value.
    Unsupported,
    /// A descriptor or release card for a different binding.
    Binding,
    /// An invalid payload or coverage code.
    Payload,
    /// A payload or child was unavailable.
    Withheld(SnapshotLocation),
    /// The caller's limits prevented reading this payload or detail.
    Capacity(SnapshotLocation),
    /// The coverage evidence is absent or outside its authenticated scope.
    Unverified,
    /// Local certification exhausted its grant at the specified catalog.
    Certification(SnapshotLocation),
}

impl DescriptorFinding {
    /// P10 finding name, independent of the affected extent.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Binding => "binding",
            Self::Unsupported => "unsupported",
            Self::Withheld(_) => "withheld",
            Self::Capacity(_) => "capacity",
            Self::Certification(_) => "certification",
            Self::Payload => "payload",
            Self::Unverified => "unverified",
        }
    }
}

/// Conclusion for the selected class after applying all deciding evidence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DescriptorOutcome {
    /// The core scan supplied a complete match set or an existence witness.
    Exact,
    /// Complete core evidence or a certified exclusion proves no match.
    Absent,
    /// Deciding evidence is missing. Core rows remain partial evidence.
    Incomplete,
    /// A deciding capability is unsupported or unusable.
    Unsupported,
    /// Certified evidence contradicts verified rows or another proof.
    Failed,
}

/// Decision over an unchanged native core answer. Core rows and their
/// physical evidence remain with the caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DescriptorDecision {
    /// The only conclusion the combined evidence permits.
    pub outcome: DescriptorOutcome,
    /// Minimum verified count, including a match beyond the output limit.
    pub lower_bound: Option<u64>,
    /// Tightest certified descriptor lower bound, independent of the core.
    pub descriptor_lower: Option<u64>,
    /// Tightest applicable certified upper bound, independent of the core.
    pub upper_bound: Option<u64>,
}

#[derive(Clone, Copy)]
pub(in crate::v2) struct Decision {
    class: QueryClass,
    rows: u64,
    outcome: DescriptorOutcome,
    interval: Option<(u64, u64)>,
    complete: bool,
    blocked: bool,
}

impl Decision {
    // Required discovery returns only required entries. Apply the same
    // selection before inspecting claims supplied directly by a caller.
    pub(in crate::v2) const fn selects(required: bool, requirement: u64) -> bool {
        (requirement == 1) == required
    }

    pub(in crate::v2) fn new(class: QueryClass, grade: NativeAnswerGrade, rows: u64) -> Self {
        use NativeAnswerGrade as Grade;
        let outcome = match grade {
            Grade::Exact if rows > 0 => DescriptorOutcome::Exact,
            Grade::Absent if rows == 0 => DescriptorOutcome::Absent,
            Grade::Exact | Grade::Absent => DescriptorOutcome::Failed,
            Grade::Incomplete if class == QueryClass::Exists && rows > 0 => {
                DescriptorOutcome::Exact
            }
            Grade::Incomplete => DescriptorOutcome::Incomplete,
            Grade::UnsupportedOrder => DescriptorOutcome::Unsupported,
        };
        Self {
            class,
            rows,
            outcome,
            interval: None,
            complete: matches!(
                outcome,
                DescriptorOutcome::Exact | DescriptorOutcome::Absent
            ),
            blocked: false,
        }
    }

    fn block(&mut self, outcome: DescriptorOutcome) {
        if self.outcome != DescriptorOutcome::Failed {
            if self.outcome != DescriptorOutcome::Unsupported {
                self.outcome = outcome;
            }
            self.blocked = true;
        }
    }

    pub(in crate::v2) fn discovery_failure(&mut self) {
        self.block(DescriptorOutcome::Incomplete);
    }

    pub(in crate::v2) fn finish(self) -> DescriptorDecision {
        let count =
            self.outcome == DescriptorOutcome::Incomplete && self.class == QueryClass::Count;
        DescriptorDecision {
            outcome: self.outcome,
            lower_bound: count.then_some(self.rows),
            descriptor_lower: self.interval.filter(|_| count).map(|(low, _)| low),
            upper_bound: self.interval.filter(|_| count).map(|(_, high)| high),
        }
    }

    pub(in crate::v2) fn consider(
        &mut self,
        entry: DescriptorEntry,
        inspect: impl FnOnce() -> Result<DescriptorInspection, SnapshotError>,
        covers: impl Fn(&DescriptorScope) -> bool,
    ) -> Result<DescriptorEffect, SnapshotError> {
        use DescriptorFinding as Finding;
        use DescriptorInspection as Check;
        let descriptor = entry.descriptor;
        let serves = entry.classes & self.class.mask() != 0;
        let required = entry.requirement == 1 && serves;
        let paged = super::pages::policy(descriptor.kind, descriptor.revision);
        let check = if !entry.known_policy()
            || (paged.is_none() && (!matches!(descriptor.kind, 1..=4) || descriptor.revision != 1))
        {
            Check::Unsupported
        } else if entry.paged_mismatch()
            || (descriptor.kind == 3 && descriptor.coverage != 3)
            || (descriptor.kind == 4 && descriptor.coverage != 4)
        {
            Check::Payload
        } else {
            match inspect() {
                Err(SnapshotError::DescriptorWithheld(at)) => Check::Withheld(at),
                Err(SnapshotError::DescriptorCapacity(at)) => Check::Capacity(at),
                Err(
                    SnapshotError::Identity
                    | SnapshotError::Structure
                    | SnapshotError::Extent
                    | SnapshotError::Wire(_)
                    | SnapshotError::Damaged(_)
                    | SnapshotError::Framing(_),
                ) => Check::Payload,
                value => value?,
            }
        };
        let finding = match check {
            Check::Unsupported => Finding::Unsupported,
            Check::Binding => Finding::Binding,
            Check::Payload => Finding::Payload,
            Check::Withheld(at) => Finding::Withheld(at),
            Check::Capacity(at) => Finding::Capacity(at),
            Check::UnverifiedWitness => Finding::Unverified,
            Check::Advisory if matches!(descriptor.coverage, 1 | 4) => Finding::Unverified,
            Check::Advisory => return Ok(DescriptorEffect::Ignored),
            Check::Candidates(scope)
            | Check::Exclusion(scope)
            | Check::CountInterval(scope, _, _)
                if !covers(&scope) =>
            {
                Finding::Unverified
            }
            Check::Candidates(_) => {
                return Ok(if serves && matches!(descriptor.coverage, 1 | 2) {
                    DescriptorEffect::Candidates
                } else {
                    DescriptorEffect::Ignored
                });
            }
            Check::Exclusion(_) if serves && descriptor.coverage == 1 => {
                if self.rows != 0 || self.interval.is_some_and(|(lo, _)| lo > 0) {
                    self.outcome = DescriptorOutcome::Failed;
                } else {
                    // A missing obligation can prevent a decision without
                    // erasing evidence that contradicts another claim.
                    self.complete = true;
                    if !self.blocked && self.outcome == DescriptorOutcome::Incomplete {
                        self.outcome = DescriptorOutcome::Absent;
                    }
                }
                return Ok(DescriptorEffect::Exclusion);
            }
            Check::CountInterval(_, lower, upper)
                if serves && descriptor.coverage == 4 && self.class == QueryClass::Count =>
            {
                let (low, high) = self
                    .interval
                    .map_or((lower, upper), |(lo, hi)| (lo.max(lower), hi.min(upper)));
                if low > high || high < self.rows || (self.complete && low > self.rows) {
                    self.outcome = DescriptorOutcome::Failed;
                }
                self.interval = Some((low, high));
                return Ok(DescriptorEffect::Bound);
            }
            Check::Exclusion(_) | Check::CountInterval(_, _, _) => {
                return Ok(DescriptorEffect::Ignored);
            }
        };
        if required {
            match finding {
                Finding::Unverified => {}
                Finding::Withheld(_) | Finding::Capacity(_) | Finding::Certification(_) => {
                    self.discovery_failure();
                }
                Finding::Unsupported | Finding::Binding | Finding::Payload => {
                    self.block(DescriptorOutcome::Unsupported);
                }
            }
        }
        Ok(DescriptorEffect::Finding(finding))
    }
}

/// Per-entry evidence for the requested class.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DescriptorEffect {
    /// No result depends on this information.
    Ignored,
    /// The verified candidates can guide evaluation of the unchanged core rows.
    Candidates,
    /// An exclusion covers the complete query.
    Exclusion,
    /// A bound applies to the selected feature.
    Bound,
    /// The invocation could not use this claim as issued.
    Finding(DescriptorFinding),
}

/// A request to combine descriptor evidence with a native scan.
#[derive(Clone, Copy, Debug)]
pub struct DescriptorQuery<'a> {
    /// Requested operation.
    pub class: QueryClass,
    /// Audience of the core scan and every applicable coverage proof.
    pub audience: u64,
    /// Policy for acquiring and interpreting descriptor evidence.
    pub invocation: DescriptorInvocation<'a>,
}

/// Evidence from one quad scan, borrowed so that the original rows,
/// missing ranges and member identities remain available to the caller.
#[derive(Debug, Clone, Copy)]
pub struct DescriptorCore<'a> {
    manifest: Option<&'a [u8; 32]>,
    grade: NativeAnswerGrade,
    matches: u64,
}

impl<'a> DescriptorCore<'a> {
    /// Start with no verified rows before opening a core cursor. A verified
    /// exclusion can decide absence. An incomplete decision without a
    /// missing obligation requires the ordinary scan for a witness.
    #[must_use]
    pub const fn unscanned(binding: &'a super::SnapshotBinding) -> Self {
        Self {
            manifest: Some(&binding.manifest.digest),
            grade: NativeAnswerGrade::Incomplete,
            matches: 0,
        }
    }
}

impl<'a> From<&'a NativeAnswer<[u64; 4]>> for DescriptorCore<'a> {
    fn from(answer: &'a NativeAnswer<[u64; 4]>) -> Self {
        Self {
            manifest: answer.evidence.verified.first(),
            grade: answer.grade,
            matches: answer.rows.len() as u64 + u64::from(answer.evidence.output_limited),
        }
    }
}

impl<'a> From<&'a ShardAnswer> for DescriptorCore<'a> {
    fn from(answer: &'a ShardAnswer) -> Self {
        Self {
            manifest: answer.verified.first(),
            grade: answer.grade,
            matches: answer.rows.len() as u64 + u64::from(answer.output_limited),
        }
    }
}

impl SnapshotSelection {
    /// Judge a core scan and its independently verified descriptor evidence.
    ///
    /// Supply a native layout or shard set scan over this selected dataset, audience and requested
    /// extent. For a count, each row must represent one distinct covered quad.
    /// The reader authenticates each payload before passing it to the
    /// inspection callback. Check the grammar, selected binding and
    /// the law for the original query. Report an unavailable payload or detail
    /// with its location. An assertion alone never establishes coverage.
    /// Descriptor coverage requires the public audience (code 1). A matching
    /// query and assertion cannot select another audience for a public manifest.
    /// The observation callback receives each consulted claim and its effect.
    /// Failures of class discovery are reported without an entry.
    ///
    /// # Errors
    /// Returns a selector error if the scan names another manifest, or a
    /// transport, storage, catalog or inspection error.
    /// Missing deciding evidence and unsupported claims are query outcomes.
    /// This policy recognizes kinds 1 through 4 at revision 1 and the paged
    /// families of P10 §8.7. Return an unsupported inspection for any
    /// grammar the client lacks.
    pub fn judge_descriptors<'a, R: SnapshotRangeInput>(
        &self,
        reader: &mut SnapshotReader<R>,
        core: impl Into<DescriptorCore<'a>>,
        query: DescriptorQuery<'_>,
        mut inspect: impl FnMut(
            &mut SnapshotReader<R>,
            DescriptorRef,
            &DescriptorBlock,
        ) -> Result<DescriptorInspection, SnapshotError>,
        mut observe: impl FnMut(Option<DescriptorRef>, DescriptorEffect),
    ) -> Result<DescriptorDecision, SnapshotError> {
        let core = core.into();
        if core.manifest != Some(&self.binding().manifest.digest) {
            return Err(SnapshotError::Selector);
        }
        // A quad scan hits its output limit only on the first verified match
        // it cannot retain. The vector of four-rank rows fits in isize bytes,
        // so this extra match cannot overflow a u64.
        let mut decision = Decision::new(query.class, core.grade, core.matches);
        let required = matches!(query.invocation, DescriptorInvocation::Required { .. });
        let mut apply = |reader: &mut SnapshotReader<R>, entry: DescriptorEntry| {
            if !Decision::selects(required, entry.requirement) {
                return Ok(());
            }
            let descriptor = entry.descriptor;
            let effect = decision.consider(
                entry,
                || {
                    let block = descriptor.read_payload(reader)?;
                    inspect(reader, descriptor, &block)
                },
                |scope| {
                    !self.manifest().is_private()
                        && query.audience == 1
                        && scope.covers(self.binding(), self.dataset(), query.audience, descriptor)
                },
            )?;
            observe(Some(descriptor), effect);
            Ok::<_, SnapshotError>(())
        };
        match query.invocation {
            DescriptorInvocation::CoreOnly => {}
            DescriptorInvocation::Accelerator(entries) => {
                for &entry in entries {
                    apply(reader, entry)?;
                }
            }
            DescriptorInvocation::Required {
                limits,
                certificate,
            } => {
                let discovery =
                    self.required_descriptors(reader, query.class as u8, limits, certificate);
                match discovery {
                    Ok(discovery)
                        if discovery
                            .certificate
                            .is_some_and(|proof| proof.unsupported & query.class.mask() != 0) =>
                    {
                        decision.block(DescriptorOutcome::Unsupported);
                        observe(
                            None,
                            DescriptorEffect::Finding(DescriptorFinding::Unsupported),
                        );
                    }
                    Ok(discovery)
                        if discovery.certificate.is_some_and(|proof| {
                            proof.invalid_payload & query.class.mask() != 0
                        }) =>
                    {
                        decision.block(DescriptorOutcome::Unsupported);
                        observe(None, DescriptorEffect::Finding(DescriptorFinding::Payload));
                    }
                    Ok(discovery) => {
                        for descriptor in discovery.descriptors {
                            apply(
                                reader,
                                DescriptorEntry {
                                    descriptor,
                                    requirement: 1,
                                    classes: super::pages::policy(
                                        descriptor.kind,
                                        descriptor.revision,
                                    )
                                    .map_or_else(|| query.class.mask(), |(_, classes)| classes),
                                },
                            )?;
                        }
                    }
                    Err(SnapshotError::UnsupportedRequirement(_)) => {
                        decision.block(DescriptorOutcome::Unsupported);
                        observe(
                            None,
                            DescriptorEffect::Finding(DescriptorFinding::Unsupported),
                        );
                    }
                    Err(SnapshotError::DescriptorCapacity(at)) => {
                        decision.discovery_failure();
                        observe(
                            None,
                            DescriptorEffect::Finding(DescriptorFinding::Certification(at)),
                        );
                    }
                    Err(SnapshotError::DescriptorWithheld(at)) => {
                        decision.discovery_failure();
                        observe(
                            None,
                            DescriptorEffect::Finding(DescriptorFinding::Withheld(at)),
                        );
                    }
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(decision.finish())
    }
}

/// A blocked count still rejects contradictory evidence in either order.
#[test]
fn exclusion_survives_a_missing_obligation() {
    use crate::v2::snapshot::ProjectionVariant;
    let claim = |kind, coverage| {
        let descriptor = DescriptorRef {
            kind,
            revision: 1,
            coverage,
            payload: SnapshotLocation {
                start: 0,
                encoded: 1,
                decoded: 1,
                digest: [kind; 32],
            },
        };
        let entry = DescriptorEntry {
            descriptor,
            requirement: 1,
            classes: QueryClass::Count.mask(),
        };
        let scope = DescriptorScope {
            state: [5; 32],
            variant: ProjectionVariant::Visible,
            audience: 1,
            dataset: [6; 32],
            manifest: [7; 32],
            kind,
            revision: 1,
            payload: descriptor.payload.digest,
            coverage,
        };
        (entry, scope)
    };
    let (index, exclusion) = claim(1, 1);
    let (summary, bound) = claim(4, 4);
    let (missing, _) = claim(2, 2);
    for lower in [0, 1] {
        let absent = (index, DescriptorInspection::Exclusion(exclusion));
        let count = (
            summary,
            DescriptorInspection::CountInterval(bound, lower, 1),
        );
        let withheld = (
            missing,
            DescriptorInspection::Withheld(missing.descriptor.payload),
        );
        for order in [
            [withheld, absent, count],
            [withheld, count, absent],
            [count, absent, withheld],
        ] {
            let mut result = Decision::new(QueryClass::Count, NativeAnswerGrade::Incomplete, 0);
            for (entry, evidence) in order {
                result.consider(entry, || Ok(evidence), |_| true).unwrap();
            }
            assert_eq!(
                result.finish().outcome,
                if lower == 0 {
                    DescriptorOutcome::Incomplete
                } else {
                    DescriptorOutcome::Failed
                }
            );
        }
    }
}
