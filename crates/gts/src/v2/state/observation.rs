// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P12 §7. Evaluate the original immutable carrier in file order.
//! Authority, signature validity, historical truth and currency remain
//! separate decisions. Verifying a statement never runs guest code.

mod dependencies;
mod issue;
mod projection;
mod statement;
pub use issue::{Archive, Attestation};
pub use projection::Graph;

pub use statement::{Execution, FieldRange, Instant, Outcome, Scope, Statement, Transition};

use super::{
    Current, Digest, Error, Finding, Freshness, Frozen, Meter, Release, Resource, ValueName,
    definition::RECORD, evidence, protection::Plain,
};
use crate::FastMap;
use crate::v2::{RdfGraph, ReadLimits, SignatureInputs, certification, fields::Fields};

/// A frozen subject supplied independently of the validation carrier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Subject {
    /// Effective identifier of the release commit.
    pub release: Digest,
    /// Admitted state definition.
    pub definition: ValueName,
    /// Persistent state identifier.
    pub instance: Digest,
    /// State epoch.
    pub epoch: u64,
    /// Frozen generation.
    pub generation: u64,
    /// P4 image name and byte length.
    pub image: ValueName,
    /// P4 manifest name and byte length.
    pub manifest: ValueName,
}

impl Subject {
    /// Pins of a verified export, with no assertion about transaction identity.
    #[must_use]
    pub fn frozen(export: &Frozen) -> Self {
        let head = export.head();
        let [(image, _), (manifest, _)] = export.objects();
        Self {
            release: head.release,
            definition: head.definition,
            instance: head.instance,
            epoch: head.epoch,
            generation: head.generation,
            image,
            manifest,
        }
    }

    fn admitted(&self, release: &Release<'_>) -> bool {
        self.release == release.admission.release
            && self.definition == release.admission.definition
            && self.instance == release.definition.instance
            && self.epoch == release.definition.epoch
            && self.image.length == release.definition.initial.length
            && (self.generation != 0 || self.image == release.definition.initial)
    }
}

/// Independent host approval for signing or trusting one exact subject
/// and scope. Verify the grant source outside the carrier.
#[derive(Clone, Copy)]
pub struct ValidatorGrant<'a> {
    /// Signer's P6 composite identifier.
    pub signer: Digest,
    /// Approved role label.
    pub role: &'a str,
    /// Exact image and manifest authorized for this grant.
    pub subject: Subject,
    /// Exact fields, use, audience, policy, evidence and operation.
    pub scope: &'a Scope<'a>,
    /// First admitted Unix second.
    pub from: i64,
    /// First excluded Unix second.
    pub until: i64,
}
purrdf_hash::debug_non_exhaustive!(['a] ValidatorGrant<'a> {});

impl ValidatorGrant<'_> {
    fn permits(&self, subject: &Subject, value: &Statement<'_>, at: i64) -> bool {
        self.signer == value.signer
            && self.role == value.role
            && self.subject == *subject
            && value.subject == subject.manifest
            && value.scope.use_for.is_some()
            && *self.scope == value.scope
            && (self.from..self.until).contains(&at)
    }
}

/// One dimension of an observation. A missing credential differs
/// from a verified credential with no applicable authority.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// Checked under the applicable independent inputs.
    Verified,
    /// No statement or time evidence was supplied.
    Absent,
    /// A contradiction was established.
    Invalid,
    /// The signing key or its grant lacks authority.
    Untrusted,
    /// The required object is hidden.
    Opaque,
    /// The key or externally fetched object was unavailable.
    Unavailable,
    /// No admitted object resolved the reference.
    Incomplete,
    /// The verifier cannot establish the requested kind of evidence.
    Unsupported,
}

/// A single result in carrier order. Preserve the full original bytes
/// under the same audience policy for subsequent verification.
pub struct Judgment {
    /// Statement pin, absent for an unsigned manifest.
    pub statement: Option<ValueName>,
    /// Offset of this particular assertion in the original file.
    pub offset: Option<usize>,
    /// Signer declared by the assertion.
    pub signer: Option<Digest>,
    /// Whether the fields, policy and independent use match.
    pub scope: Status,
    /// Direct P6 signature and covering commit.
    pub signature: Status,
    /// Independent role grant and key trust at the evaluation instant.
    pub authority: Status,
    /// Claimed evaluation time, independent from certification.
    pub claimed: Option<Instant>,
    /// Whether the report's archival bound covers this assertion.
    pub independent_time: Status,
    /// Signed policy outcome.
    pub outcome: Option<Outcome>,
    /// Whether every required object resolved.
    pub completeness: Status,
    /// Unresolved P4 pins in encoded order.
    pub missing: Vec<ValueName>,
}
purrdf_hash::debug_non_exhaustive!(Judgment {});

/// Results common to one exact image, and its individual statements.
/// An unsigned manifest has one row with absent signature and outcome.
pub struct Report {
    /// Result of verifying the complete image and manifest.
    pub image: Status,
    /// Currency under the independent manifest witness.
    pub freshness: Freshness,
    /// Trusted evaluation instant in Unix seconds.
    pub evaluated: i64,
    /// Overall P11 evidence. Check each judgment for actual coverage.
    pub independent_time: Status,
    /// Existence bound for rows with verified independent time.
    pub bound: Option<certification::GenerationTime>,
    /// All selected statements in original order.
    pub statements: Vec<Judgment>,
}
purrdf_hash::debug_non_exhaustive!(Report {});

impl Report {
    /// Check a row of this report against a reliance policy.
    /// An absent assertion can never pass.
    #[must_use]
    pub fn accepts(&self, index: usize, require_current: bool, require_timestamp: bool) -> bool {
        self.image == Status::Verified
            && (!require_current || self.freshness == Freshness::Current)
            && self.statements.get(index).is_some_and(|row| {
                (!require_timestamp || row.independent_time == Status::Verified)
                    && row.scope == Status::Verified
                    && row.signature == Status::Verified
                    && row.authority == Status::Verified
                    && row.completeness == Status::Verified
                    && row.outcome == Some(Outcome::Pass)
            })
    }
}

/// Independent verification inputs. Resolve any external asset by its
/// exact pin before the host permits its use. Do not derive these
/// requirements from an assertion in the file.
pub struct Check<'a> {
    /// Target image and original manifest.
    pub subject: Subject,
    /// Required scope, including the purpose and audience.
    pub requested: &'a Scope<'a>,
    /// Invocation audience established independently from the statement.
    /// Required for an execution-dependent judgment.
    pub invocation_audience: Option<Digest>,
    /// Independently authorized validators.
    pub grants: &'a [ValidatorGrant<'a>],
    /// Trusted local time in Unix seconds.
    pub at: i64,
    /// Optional manifest witness. Decision identifiers do not enter currency.
    pub current: Option<Current>,
    /// Held keys and P6 trust.
    pub keys: &'a SignatureInputs<'a>,
    /// Explicit host fetches for external P4 declarations. A missing
    /// byte slice records a failed fetch. No absent object is fetched
    /// implicitly and no network access is attempted.
    pub external: &'a [(ValueName, Option<&'a [u8]>)],
    /// Independently verified P11 evidence for this exact carrier.
    pub time: Option<&'a TimeProof<'a>>,
    /// Expected P3 state and optional separately certified P10 publication.
    pub graph: Option<Graph<'a>>,
    /// Independently verified projection for the preceding generation
    /// when a transition relies on one.
    pub previous_graph: Option<Graph<'a>>,
}
purrdf_hash::debug_non_exhaustive!(['a] Check<'a> {});

/// Result of a separate P11 policy 2 verification. Retains a borrow of
/// the exact certified carrier so that a timestamp cannot be transplanted.
pub struct TimeProof<'a> {
    carrier: &'a [u8],
    at: i64,
    report: certification::Report,
}
purrdf_hash::debug_non_exhaustive!(['a] TimeProof<'a> {});

impl<'a> TimeProof<'a> {
    /// Check the original archive and timestamp under the host's independent
    /// policy, provider, checkpoint and P11 limits. The P11 verifier charges
    /// its own work. Keep its findings even if no bound can be established.
    ///
    /// # Errors
    /// Refuse any policy other than archival and propagate setup errors.
    pub fn verify<P: certification::Evidence>(
        carrier: &'a [u8],
        policy: certification::Policy<'_>,
        limits: certification::Limits,
        provider: &P,
        checkpoint: Option<certification::Head>,
    ) -> Result<Self, certification::Error<certification::TrustError>> {
        if policy.mode != certification::Mode::Archival {
            return Err(certification::Error::Policy);
        }
        let report = certification::inspect(carrier, policy, limits, provider, checkpoint)?;
        Ok(Self {
            carrier,
            at: policy.verification_time,
            report,
        })
    }

    /// Full P11 findings including native evidence and provider errors.
    #[must_use]
    pub const fn report(&self) -> &certification::Report {
        &self.report
    }

    fn judge(
        &self,
        bytes: &[u8],
        at: i64,
        meter: &mut Meter,
    ) -> Result<(Status, Option<certification::GenerationTime>), Error> {
        use certification::Status as S;
        meter.debit(Resource::Work, bytes.len() as u64)?;
        if self.at != at || self.carrier != bytes {
            return Ok((Status::Invalid, None));
        }
        let report = &self.report;
        let status = match report.status {
            S::Certified | S::UncertifiedSuffix => {
                if report.head.is_none() {
                    return Ok((Status::Absent, None));
                }
                let time = report
                    .evidence
                    .as_ref()
                    .and_then(|v| v.timestamp.as_ref())
                    .ok_or(Error::Invalid)?;
                meter.debit(Resource::Work, time.fraction.len() as u64)?;
                return Ok((
                    Status::Verified,
                    Some(certification::GenerationTime {
                        seconds: time.seconds,
                        leap_second: time.leap_second,
                        fraction: super::copy(&time.fraction)?,
                    }),
                ));
            }
            S::Absent => Status::Absent,
            S::Refused => Status::Unavailable,
            S::Untrusted => Status::Untrusted,
            S::Torn | S::Invalid | S::CheckpointMismatch => Status::Invalid,
        };
        Ok((status, None))
    }
}

type Objects<'a> = FastMap<Digest, &'a [u8]>;

/// A verified historical image borrowed from an observation carrier.
/// It establishes no statement, transaction or currency on its own.
pub struct Image<'a> {
    fields: &'a super::layout::Table,
    subject: Subject,
    data: purrdf_model::layout::StateImage<&'a [u8]>,
}
purrdf_hash::debug_non_exhaustive!(['a] Image<'a> {});

impl Image<'_> {
    /// Read one element under an independent grant for the exact frozen
    /// subject and physical field spans. The value borrows the carrier.
    ///
    /// # Errors
    /// Reject a missing grant, invalid field, index or exhausted budget.
    pub fn read(
        &self,
        field: u64,
        index: u64,
        grant: impl FnOnce(Subject, super::Access) -> Result<(), Error>,
        meter: &mut Meter,
    ) -> Result<Option<purrdf_model::layout::Value<'_>>, Error> {
        self.fields
            .read_checked(&self.data, field, index, |a| grant(self.subject, a), meter)
    }
}

struct View<'a> {
    values: Objects<'a>,
    // Frame offset and order within the verified blob ledger. Pack
    // members share one offset and retain their directory order.
    positions: FastMap<Digest, (usize, usize)>,
    unavailable: crate::FastSet<Digest>,
    statements: Vec<evidence::Occurrence<'a>>,
    manifest: Option<usize>,
}

impl<'a> View<'a> {
    fn collect(
        release: &Release<'_>,
        graph: &'a RdfGraph<'_>,
        carrier: &[u8],
        target: &Subject,
        external: &[(ValueName, Option<&'a [u8]>)],
        meter: &mut Meter,
    ) -> Result<Self, Error> {
        meter.debit(Resource::Work, release.prefix.len() as u64)?;
        if !carrier.starts_with(release.prefix) || !graph.blob_length_conflicts.is_empty() {
            return Err(Error::Mismatch);
        }
        let mut values = Objects::default();
        let mut positions = FastMap::<Digest, (usize, usize)>::default();
        meter.debit(Resource::Work, graph.blobs.len() as u64)?;
        values.try_reserve(graph.blobs.len())?;
        positions.try_reserve(graph.blobs.len())?;
        let visible = &graph.references.visible;
        for (index, blob) in graph.blobs.iter().enumerate() {
            if !visible.hides_blob(&blob.name.digest) {
                values.insert(blob.name.digest, blob.bytes.as_ref());
                let first = positions
                    .entry(blob.name.digest)
                    .or_insert((blob.offset, index));
                if first.0 != blob.offset
                    && evidence::committed_segment(graph, first.0, meter)?.is_none()
                {
                    *first = (blob.offset, index);
                }
            }
        }
        meter.debit(Resource::References, external.len() as u64)?;
        let mut unavailable = crate::FastSet::default();
        unavailable.try_reserve(external.len())?;
        values.try_reserve(external.len())?;
        positions.try_reserve(external.len())?;
        if !external.is_empty() {
            let mut declared = FastMap::default();
            meter.debit(Resource::Work, graph.external_blobs.len() as u64)?;
            declared.try_reserve(graph.external_blobs.len())?;
            for blob in &graph.external_blobs {
                let first = declared.entry(blob.name.digest).or_insert(blob);
                if first.offset != blob.offset
                    && evidence::committed_segment(graph, first.offset, meter)?.is_none()
                {
                    *first = blob;
                }
            }
            for &(name, fetched) in external {
                if visible.hides_blob(&name.digest) {
                    continue;
                }
                let Some(blob) = declared.remove(&name.digest) else {
                    return Err(Error::Mismatch);
                };
                if blob.name != name || values.contains_key(&name.digest) {
                    return Err(Error::Mismatch);
                }
                positions.insert(name.digest, (blob.offset, 0));
                if let Some(bytes) = fetched {
                    meter.debit(Resource::Input, bytes.len() as u64)?;
                    if bytes.len() as u64 != name.length || meter.unit(bytes)? != name.digest {
                        return Err(Error::Invalid);
                    }
                    values.insert(name.digest, bytes);
                } else {
                    unavailable.insert(name.digest);
                }
            }
        }
        let manifest = positions.get(&target.manifest.digest).map(|p| p.0);
        let mut statements = Vec::new();
        evidence::visit(
            graph,
            carrier,
            meter,
            |frame| frame.offset >= release.prefix.len(),
            |blob, meter| {
                if let Some(data) = values.get(&blob.name.digest) {
                    // Preserve the order of every assertion, including duplicate
                    // names with different signatures. Other P4 assets stay inert.
                    let mut fields = Fields::new(data);
                    if fields.array().is_ok() && matches!(fields.text(), Ok(statement::RECORD_TAG))
                    {
                        fields.uint()?;
                        if super::definition::pin(&mut fields)? != target.manifest {
                            return Ok(false);
                        }
                        if manifest.is_some_and(|offset| offset >= blob.frame.offset) {
                            return Err(Error::Invalid);
                        }
                        let count = statements.len() as u64 + 1;
                        if count > 1024 {
                            return Err(Error::Capacity {
                                resource: Resource::References,
                                requested: count,
                            });
                        }
                        meter.debit(Resource::References, 1)?;
                        statements.try_reserve(1)?;
                        statements.push(blob);
                    }
                }
                Ok(false)
            },
        )?;
        Ok(Self {
            values,
            positions,
            unavailable,
            statements,
            manifest,
        })
    }
}

impl<'a> View<'a> {
    fn placement(
        &self,
        release: &Release<'_>,
        graph: &RdfGraph<'_>,
        image: ValueName,
        manifest: ValueName,
        meter: &mut Meter,
    ) -> Result<usize, Error> {
        let &(offset, index) = self
            .positions
            .get(&manifest.digest)
            .ok_or(Error::Incomplete)?;
        let &body = self.positions.get(&image.digest).ok_or(Error::Incomplete)?;
        if body >= (offset, index)
            || evidence::committed_segment(graph, body.0, meter)?.is_none()
            || evidence::committed_segment(graph, offset, meter)?
                .is_none_or(|segment| segment <= release.operations.segment)
        {
            return Err(Error::Invalid);
        }
        Ok(offset)
    }

    fn object(&self, name: ValueName, meter: &mut Meter) -> Result<&'a [u8], Error> {
        meter.debit(Resource::References, 1)?;
        let bytes = *self.values.get(&name.digest).ok_or(Error::Incomplete)?;
        if bytes.len() as u64 != name.length {
            return Err(Error::Mismatch);
        }
        Ok(bytes)
    }

    fn image<'r>(
        &self,
        release: &'r Release<'_>,
        graph: &RdfGraph<'_>,
        subject: &Subject,
        binding: Option<Graph<'_>>,
        meter: &mut Meter,
    ) -> Result<Option<Image<'r>>, Error>
    where
        'a: 'r,
    {
        if !subject.admitted(release) {
            return Ok(None);
        }
        self.placement(release, graph, subject.image, subject.manifest, meter)?;
        if subject.manifest.length > RECORD {
            return Err(Error::Capacity {
                resource: Resource::Decoded,
                requested: subject.manifest.length,
            });
        }
        let manifest = self.object(subject.manifest, meter)?;
        let image = self.object(subject.image, meter)?;
        meter.debit(Resource::Decoded, subject.manifest.length)?;
        meter.debit(Resource::Decoded, subject.image.length)?;
        if meter.unit(image)? != subject.image.digest
            || meter.unit(manifest)? != subject.manifest.digest
        {
            return Ok(None);
        }
        let (record, name) = release.manifest_for(
            subject.generation,
            subject.image.digest,
            binding.map(Graph::pins),
            meter,
        )?;
        if name != subject.manifest || record.0 != manifest {
            return Ok(None);
        }
        let image = release.fields.open(image, &release.assets, meter)?;
        Ok(Some(Image {
            data: image,
            fields: &release.fields,
            subject: *subject,
        }))
    }
}

struct Required<'a> {
    release: &'a Release<'a>,
    view: &'a View<'a>,
    graph: &'a RdfGraph<'a>,
    check: &'a Check<'a>,
    bytes: &'a [u8],
    projection: Status,
    missing_binding: bool,
}

impl Check<'_> {
    fn statement(
        &self,
        blob: &evidence::Occurrence<'_>,
        required: &Required<'_>,
        meter: &mut Meter,
    ) -> Result<Judgment, Error> {
        let bytes = required.view.object(blob.name, meter)?;
        let value = Statement::read(bytes, required.release, meter)?;
        let (signature, trusted) = blob.signature(value.signer, meter)?;
        let signature = match signature {
            Finding::Verified => Status::Verified,
            Finding::Unavailable => Status::Unavailable,
            _ => Status::Invalid,
        };
        let (completeness, missing) =
            required.resolve(&self.subject, self.requested, Some(&value.scope), meter)?;
        let scope = if value.scope.use_for.is_none() {
            Status::Unsupported
        } else if value.subject == self.subject.manifest
            && value.scope == *self.requested
            && value.scope.admits_invocation(self.invocation_audience)
        {
            Status::Verified
        } else {
            Status::Invalid
        };
        meter.debit(Resource::References, self.grants.len() as u64)?;
        meter.debit(
            Resource::Work,
            (self.grants.len() as u64)
                .checked_mul(bytes.len() as u64)
                .ok_or(Error::Overflow)?,
        )?;
        let authority = if value.scope.use_for.is_none() {
            Status::Unsupported
        } else if signature != Status::Verified {
            signature
        } else if trusted
            && self
                .grants
                .iter()
                .any(|g| g.permits(&self.subject, &value, self.at))
        {
            Status::Verified
        } else {
            Status::Untrusted
        };
        Ok(Judgment {
            statement: Some(blob.name),
            offset: Some(blob.frame.offset),
            signer: Some(value.signer),
            scope,
            signature,
            authority,
            claimed: Some(value.claimed),
            independent_time: Status::Absent,
            outcome: Some(value.outcome),
            completeness,
            missing,
        })
    }
}

impl Release<'_> {
    /// Read the complete original archive. Supply the exact admitted
    /// release and an independent subject, scope, P6 trust and witness.
    /// Keep all returned evidence inside the authorized audience.
    ///
    /// # Errors
    /// Refuse an incomplete or foreign carrier, unsupported operation,
    /// malformed records or exhausted limits. An unproved assertion
    /// cannot establish a successful validation.
    pub fn verify_observations(
        &self,
        bytes: &[u8],
        check: &Check<'_>,
        limits: ReadLimits,
        meter: &mut Meter,
    ) -> Result<Report, Error> {
        self.inspect_observations(bytes, check, limits, meter, |report, _, _| Ok(report))
    }

    /// Verify the full carrier and lend a verified image to the authorized
    /// host after collecting all judgments. Enforce the required reliance
    /// policy on the report before disclosing any field.
    ///
    /// # Errors
    /// Propagate verification failures and the host's refusal. The callback
    /// receives no image when its verification fails.
    pub fn inspect_observations<T>(
        &self,
        bytes: &[u8],
        check: &Check<'_>,
        limits: ReadLimits,
        meter: &mut Meter,
        consume: impl FnOnce(Report, Option<Image<'_>>, &mut Meter) -> Result<T, Error>,
    ) -> Result<T, Error> {
        if check.requested.use_for.is_none() {
            return Err(Error::Invalid);
        }
        let graph = evidence::read(bytes, limits, check.keys, meter)?;
        let view = View::collect(self, &graph, bytes, &check.subject, check.external, meter)?;
        let mut required = Required {
            release: self,
            view: &view,
            graph: &graph,
            check,
            bytes,
            projection: Status::Verified,
            missing_binding: false,
        };
        let (image, verified) = required.image(meter)?;
        if let (Some(binding), Some(manifest)) = (check.graph, view.manifest) {
            let mut missing = false;
            required.projection = binding.check(
                &required,
                check.subject.image,
                manifest,
                &mut missing,
                meter,
            )?;
            required.missing_binding = missing;
        }
        let mut statements = Vec::new();
        statements.try_reserve_exact(view.statements.len().max(1))?;
        if view.statements.is_empty() {
            let (completeness, missing) =
                required.resolve(&check.subject, check.requested, None, meter)?;
            statements.push(Judgment {
                statement: None,
                offset: None,
                signer: None,
                scope: Status::Absent,
                signature: Status::Absent,
                authority: Status::Absent,
                claimed: None,
                independent_time: Status::Absent,
                outcome: None,
                completeness,
                missing,
            });
        }
        for blob in &view.statements {
            statements.push(check.statement(blob, &required, meter)?);
        }
        let target = &check.subject;
        let freshness = check.current.map_or(Freshness::Unknown, |w| {
            w.manifest_status(
                target.instance,
                target.epoch,
                target.generation,
                target.manifest,
            )
        });
        let (independent_time, bound) = if let Some(time) = check.time {
            let result = time.judge(bytes, check.at, meter)?;
            // The P11 opener starts a new segment. A covered frame in
            // the certified prefix precedes it with its covering commit.
            for row in &mut statements {
                let offset = row.offset.or(view.manifest);
                row.independent_time = if result.0 == Status::Verified
                    && time
                        .report
                        .head
                        .as_ref()
                        .is_none_or(|head| offset.is_none_or(|at| (at as u64) >= head.offset))
                {
                    Status::Absent
                } else {
                    result.0
                };
            }
            result
        } else {
            (Status::Absent, None)
        };
        consume(
            Report {
                image,
                freshness,
                evaluated: check.at,
                statements,
                independent_time,
                bound,
            },
            verified,
            meter,
        )
    }
}
