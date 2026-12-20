// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P10 QS-13 through QS-15. Combine verified core rows with descriptor
//! evidence without granting a descriptor authority to manufacture a row.

use super::{
    CatalogCertificate, DescriptorBlock, DescriptorEntry, DescriptorLimits, DescriptorRef,
    DescriptorScope, SnapshotError, SnapshotLocation, SnapshotRangeInput, SnapshotReader,
    SnapshotSelection,
};
use crate::v2::snapshot::native::{NativeAnswer, NativeAnswerGrade};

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
    /// The coverage evidence is absent or outside its authenticated scope.
    Unverified,
    /// Local certification exhausted its grant at the specified catalog.
    Certification(SnapshotLocation),
}

/// Conclusion for the selected class after applying all deciding evidence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DescriptorOutcome {
    /// The complete core scan supplied matches.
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
    /// Number of verified core rows for an incomplete distinct-quad count.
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
    pub(in crate::v2) fn new<T>(class: QueryClass, core: &NativeAnswer<T>) -> Self {
        use NativeAnswerGrade as Grade;
        let rows = core.rows.len() as u64;
        let outcome = match core.grade {
            Grade::Exact if rows > 0 => DescriptorOutcome::Exact,
            Grade::Absent if rows == 0 => DescriptorOutcome::Absent,
            Grade::Exact | Grade::Absent => DescriptorOutcome::Failed,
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
        let count = !self.blocked
            && self.outcome == DescriptorOutcome::Incomplete
            && self.class == QueryClass::Count;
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
        let check = if !entry.known_policy()
            || !matches!(descriptor.kind, 1..=4)
            || descriptor.revision != 1
        {
            Check::Unsupported
        } else if (descriptor.kind == 3 && descriptor.coverage != 3)
            || (descriptor.kind == 4 && descriptor.coverage != 4)
        {
            Check::Payload
        } else {
            match inspect() {
                Err(
                    SnapshotError::DescriptorWithheld(at) | SnapshotError::DescriptorCapacity(at),
                ) => Check::Withheld(at),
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
                } else if !self.blocked && self.outcome == DescriptorOutcome::Incomplete {
                    self.outcome = DescriptorOutcome::Absent;
                    self.complete = true;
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
                Finding::Withheld(_) | Finding::Certification(_) => self.discovery_failure(),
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

impl SnapshotSelection {
    /// Judge a core scan and its independently verified descriptor evidence.
    ///
    /// Supply a scan over this exact selected dataset, audience and requested
    /// extent. For a count, each row must represent one distinct covered quad.
    /// The reader authenticates each payload before passing it to the
    /// inspection callback. Check the grammar, selected binding and
    /// the law for the original query. Report an unavailable payload or detail
    /// with its location. An assertion alone never establishes coverage.
    /// The observation callback receives each consulted claim and its effect.
    /// Failures of class discovery are reported without an entry.
    ///
    /// # Errors
    /// Returns a selector error if the scan names another manifest, or a
    /// transport, storage, catalog or inspection error.
    /// Missing deciding evidence and unsupported claims are query outcomes.
    /// This policy recognizes revision 1 of kinds 1 through 4. A client
    /// lacking any of those grammars must return an unsupported inspection.
    pub fn judge_descriptors<R: SnapshotRangeInput, T>(
        &self,
        reader: &mut SnapshotReader<R>,
        core: &NativeAnswer<T>,
        query: DescriptorQuery<'_>,
        mut inspect: impl FnMut(
            &mut SnapshotReader<R>,
            DescriptorRef,
            &DescriptorBlock,
        ) -> Result<DescriptorInspection, SnapshotError>,
        mut observe: impl FnMut(Option<DescriptorRef>, DescriptorEffect),
    ) -> Result<DescriptorDecision, SnapshotError> {
        if core.evidence.verified.first() != Some(&self.binding().manifest.digest) {
            return Err(SnapshotError::Selector);
        }
        let mut decision = Decision::new(query.class, core);
        let mut apply = |reader: &mut SnapshotReader<R>, entry: DescriptorEntry| {
            let descriptor = entry.descriptor;
            let effect = decision.consider(
                entry,
                || {
                    let block = descriptor.read_payload(reader)?;
                    inspect(reader, descriptor, &block)
                },
                |scope| scope.covers(self.binding(), self.dataset(), query.audience, descriptor),
            )?;
            observe(Some(descriptor), effect);
            Ok::<_, SnapshotError>(())
        };
        match query.invocation {
            DescriptorInvocation::CoreOnly => {}
            DescriptorInvocation::Accelerator(entries) => {
                for &entry in entries {
                    if entry.requirement != 1 {
                        apply(reader, entry)?;
                    }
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
                    Ok(discovery) => {
                        for descriptor in discovery.descriptors {
                            apply(
                                reader,
                                DescriptorEntry {
                                    descriptor,
                                    requirement: 1,
                                    classes: query.class.mask(),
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
