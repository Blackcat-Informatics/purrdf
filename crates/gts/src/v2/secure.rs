// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P7 section 8 exact-object acceptance under an externally issued checkpoint.
//!
//! A whole read or a forward session binds the evidence to its original bytes.
//! The caller supplies the required signers, acceptable algorithms and expected
//! checkpoint. Each security dimension has its own verdict and findings.
//! The decision covers nested files as blobs. Before admitting a Bundle,
//! check [the whole graph](super::RdfGraph::require_current_registry)
//! and evaluate its members independently. A forward observation alone
//! cannot establish their registries.

use std::collections::TryReserveError;
use std::io::{self, Write};

use purrdf_hash::blake3;
use purrdf_lex::cbor::head;

use super::fields::{push, write_option};
use super::link::FrameClass;
use super::signature::{COMPOSITE, hash_bytes, hash_head};
use super::{FileEnd, LinkState, SignatureCheck, SignatureStatus, Visibility};

mod whole;
pub use super::forward::SecureStream;
pub(super) use whole::{Traversal, observe_input};
pub use whole::{WholeObservation, WholeReadResult, observe_whole};

type Digest = [u8; 32];

/// The P7 version 1 policy record. Keys and algorithms are strictly ascending.
#[derive(Clone, Copy, Debug)]
pub struct Policy<'a> {
    /// Policy version.
    pub version: u64,
    /// Required signer identifiers.
    pub required_key_ids: &'a [Digest],
    /// Registered algorithms the caller accepts.
    pub acceptable_algorithms: &'a [u64],
    /// Coverage rule.
    pub frame_scope: u64,
    /// Opening rule.
    pub sealed_content: u64,
    /// End-of-file rule.
    pub tail: u64,
    /// Checkpoint construction.
    pub checkpoint_kind: u64,
}

impl<'a> Policy<'a> {
    /// Require registry 3 in every segment, every named signer, opened content
    /// and an exact-byte checkpoint.
    #[must_use]
    pub const fn strict(keys: &'a [Digest], algorithms: &'a [u64]) -> Self {
        Self {
            version: 1,
            required_key_ids: keys,
            acceptable_algorithms: algorithms,
            frame_scope: 1,
            sealed_content: 1,
            tail: 1,
            checkpoint_kind: 1,
        }
    }

    fn valid(self) -> bool {
        let keys = self.required_key_ids;
        let algorithms = self.acceptable_algorithms;
        [
            self.version,
            self.frame_scope,
            self.sealed_content,
            self.tail,
            self.checkpoint_kind,
        ] == [1; 5]
            && !keys.is_empty()
            && keys.is_sorted_by(|a, b| a < b)
            && !algorithms.is_empty()
            && algorithms.is_sorted_by(|a, b| a < b)
            && algorithms.iter().all(|algorithm| *algorithm == COMPOSITE)
    }

    fn checkpoint(self, digest: &Digest) -> Digest {
        let mut hash = blake3::Hasher::new_derive_key("gts2 secure acceptance");
        hash.update(&[0x83, 1, 0x87, 1]);
        hash_head(&mut hash, head::ARRAY, self.required_key_ids.len() as u64);
        for key in self.required_key_ids {
            hash_bytes(&mut hash, key);
        }
        hash_head(
            &mut hash,
            head::ARRAY,
            self.acceptable_algorithms.len() as u64,
        );
        for &algorithm in self.acceptable_algorithms {
            hash_head(&mut hash, head::UNSIGNED, algorithm);
        }
        hash.update(&[1, 1, 1, 1]);
        hash_bytes(&mut hash, digest);
        *hash.finalize().as_bytes()
    }

    /// Issue a checkpoint for the supplied object under this policy.
    /// An invalid policy cannot issue a checkpoint.
    #[must_use]
    pub fn issue_checkpoint(self, bytes: &[u8]) -> Option<Digest> {
        self.valid()
            .then(|| self.checkpoint(blake3::hash(bytes).as_bytes()))
    }
}

/// Exact byte length and ordinary BLAKE3-256 digest of one candidate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ObjectIdentity {
    /// Number of bytes in the object.
    pub length: u64,
    /// BLAKE3-256 over every byte, in order.
    pub digest: Digest,
}

impl ObjectIdentity {
    /// Identify a contiguous candidate separately supplied to the acceptor.
    #[must_use]
    pub fn of(bytes: &[u8]) -> Self {
        Self {
            length: bytes.len() as u64,
            digest: *blake3::hash(bytes).as_bytes(),
        }
    }
}

/// Strict application decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Decision {
    /// All six dimensions meet the policy.
    Accepted = 1,
    /// At least one evaluated dimension fails.
    Rejected,
    /// A precondition prevented evaluation.
    Refused,
}

/// Independent verdict for a security dimension.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Dimension {
    /// The policy requirement holds.
    Meets = 1,
    /// The policy requirement fails.
    DoesNotMeet,
    /// A refusal prevented evaluation.
    NotEvaluated,
}

/// Comparison with the externally issued checkpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Checkpoint {
    /// The candidate has the issued identity under the supplied policy.
    Matches = 1,
    /// The checkpoint values differ.
    Differs,
    /// A refusal prevented comparison.
    NotEvaluated,
}

/// Stable finding codes from P7 section 8.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
#[non_exhaustive]
pub enum Code {
    /// The file has no segment.
    SegmentRequired = 1,
    /// Segment integrity is damaged, unchecked or outside registry 3.
    SegmentNotIntact,
    /// The anchored prefix ends before the last valid commit.
    CommittedHistoryDetached,
    /// A counted ordinary frame follows the committed prefix.
    UncommittedTail,
    /// The file ends outside an authenticated commit.
    EndNotAuthenticatedCommit,
    /// The read omitted content, items or regions.
    ContentLeftOut,
    /// An acceptable valid signature does not cover the whole required prefix.
    RequiredSignatureMissing,
    /// Segment authentication does not cover exactly its committed counted frames.
    SegmentNotAuthenticated,
    /// The required signer lacks deployment-trusted coverage.
    RequiredSignerNotTrusted,
    /// The visibility result is incomplete.
    VisibilityIncomplete,
    /// A suppression frame could not fold.
    SuppressNotFolded,
    /// A folded suppression frame lacks authentication.
    UnauthenticatedSuppress,
    /// A sealed frame remains unopened.
    SealedContentUnopened,
    /// The external checkpoint differs from the candidate checkpoint.
    CheckpointMismatch,
    /// The policy fields, key order or algorithms are invalid.
    PolicyInvalid,
    /// The reader produced an incompatible result.
    ReadResultInvalid,
    /// Sparse access cannot establish the complete file extent.
    AccessNotSupported,
    /// The input point is nonfinal or the segment ranges do not cover the candidate.
    InputNotComplete,
    /// The expected checkpoint has the wrong length.
    CheckpointInvalid,
    /// A separately supplied candidate differs from the observed bytes.
    ObservationNotBound,
}

/// A decision finding, with its segment and signer when applicable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Finding {
    /// Registered finding code.
    pub code: Code,
    /// File-relative segment ordinal.
    pub segment: Option<u64>,
    /// Required signer to which this finding applies.
    pub key_id: Option<Digest>,
}

/// The six dimensions and ordered findings of a P7 acceptance decision.
#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Acceptance {
    /// Derived decision.
    pub decision: Decision,
    /// Segment integrity, committed extent and file end.
    pub integrity: Dimension,
    /// Cryptographic coverage by each required key.
    pub cryptographic_validity: Dimension,
    /// Authentication under the caller's trust and algorithm policy.
    pub deployment_trust: Dimension,
    /// Complete and authenticated suppression record.
    pub visibility: Dimension,
    /// Every sealed frame is opened.
    pub sealed_content: Dimension,
    /// Exact-byte comparison with the supplied checkpoint.
    pub checkpoint: Checkpoint,
    /// Applicable findings in P7 reporting order.
    pub findings: Vec<Finding>,
}

impl purrdf_hash::error::StructuredError for Decision {
    purrdf_hash::error_visit! {
        Accepted => "gts-p7-decision-accepted" {},
        Rejected => "gts-p7-decision-rejected" {},
        Refused => "gts-p7-decision-refused" {},
    }
}

impl purrdf_hash::error::StructuredError for Dimension {
    purrdf_hash::error_visit! {
        Meets => "gts-p7-dimension-meets" {},
        DoesNotMeet => "gts-p7-dimension-does-not-meet" {},
        NotEvaluated => "gts-p7-dimension-not-evaluated" {},
    }
}

impl purrdf_hash::error::StructuredError for Checkpoint {
    purrdf_hash::error_visit! {
        Matches => "gts-p7-checkpoint-matches" {},
        Differs => "gts-p7-checkpoint-differs" {},
        NotEvaluated => "gts-p7-checkpoint-not-evaluated" {},
    }
}

impl purrdf_hash::error::StructuredError for Code {
    purrdf_hash::error_visit! {
        SegmentRequired => "gts-p7-code-segment-required" {},
        SegmentNotIntact => "gts-p7-code-segment-not-intact" {},
        CommittedHistoryDetached => "gts-p7-code-committed-history-detached" {},
        UncommittedTail => "gts-p7-code-uncommitted-tail" {},
        EndNotAuthenticatedCommit => "gts-p7-code-end-not-authenticated-commit" {},
        ContentLeftOut => "gts-p7-code-content-left-out" {},
        RequiredSignatureMissing => "gts-p7-code-required-signature-missing" {},
        SegmentNotAuthenticated => "gts-p7-code-segment-not-authenticated" {},
        RequiredSignerNotTrusted => "gts-p7-code-required-signer-not-trusted" {},
        VisibilityIncomplete => "gts-p7-code-visibility-incomplete" {},
        SuppressNotFolded => "gts-p7-code-suppress-not-folded" {},
        UnauthenticatedSuppress => "gts-p7-code-unauthenticated-suppress" {},
        SealedContentUnopened => "gts-p7-code-sealed-content-unopened" {},
        CheckpointMismatch => "gts-p7-code-checkpoint-mismatch" {},
        PolicyInvalid => "gts-p7-code-policy-invalid" {},
        ReadResultInvalid => "gts-p7-code-read-result-invalid" {},
        AccessNotSupported => "gts-p7-code-access-not-supported" {},
        InputNotComplete => "gts-p7-code-input-not-complete" {},
        CheckpointInvalid => "gts-p7-code-checkpoint-invalid" {},
        ObservationNotBound => "gts-p7-code-observation-not-bound" {},
    }
}

impl purrdf_hash::error::StructuredError for Finding {
    purrdf_hash::error_visit! {
        @record self {code,segment,key_id} => "gts-p7-finding" {
            "code"=>Record(&self.code),
            "segment"=>Value(self.segment.map_or(purrdf_hash::error::ErrorValue::Absent,|segment|purrdf_hash::error::ErrorValue::Unsigned(u128::from(segment)))),
            "key_id"=>Value(self.key_id.as_ref().map_or(purrdf_hash::error::ErrorValue::Absent,|key|purrdf_hash::error::ErrorValue::Bytes(key))),
        }
    }
}

impl purrdf_hash::error::StructuredError for Acceptance {
    purrdf_hash::error_visit! {
        @record self {decision, integrity, cryptographic_validity, deployment_trust, visibility, sealed_content, checkpoint, findings} => "gts-p7-acceptance" {
            "decision"=>Record(&self.decision),
            "integrity"=>Record(&self.integrity),
            "cryptographic_validity"=>Record(&self.cryptographic_validity),
            "deployment_trust"=>Record(&self.deployment_trust),
            "visibility"=>Record(&self.visibility),
            "sealed_content"=>Record(&self.sealed_content),
            "checkpoint"=>Record(&self.checkpoint),
            "findings"=>List(self.findings.iter().map(|finding|purrdf_hash::error::ErrorValue::Record(finding))),
        }
    }
}

impl Acceptance {
    /// Sparse access cannot supply the complete ordered byte extent required by P7.
    /// # Errors
    /// Returns an allocation failure if the refusal finding cannot be retained.
    pub fn from_sparse(
        _: &super::RangeAnswer<'_>,
        policy: Policy<'_>,
        expected: &[u8],
    ) -> Result<Self, TryReserveError> {
        let invalid = input_refusal(policy.valid(), expected);
        Self::refuse(invalid.unwrap_or(Code::AccessNotSupported))
    }

    fn refuse(code: Code) -> Result<Self, TryReserveError> {
        let mut findings = Vec::new();
        push(
            &mut findings,
            Finding {
                code,
                segment: None,
                key_id: None,
            },
        )?;
        Ok(Self {
            decision: Decision::Refused,
            integrity: Dimension::NotEvaluated,
            cryptographic_validity: Dimension::NotEvaluated,
            deployment_trust: Dimension::NotEvaluated,
            visibility: Dimension::NotEvaluated,
            sealed_content: Dimension::NotEvaluated,
            checkpoint: Checkpoint::NotEvaluated,
            findings,
        })
    }

    fn judge(mut findings: Vec<Finding>, matches: bool) -> Result<Self, TryReserveError> {
        let checkpoint = if matches {
            Checkpoint::Matches
        } else {
            push(
                &mut findings,
                Finding {
                    code: Code::CheckpointMismatch,
                    segment: None,
                    key_id: None,
                },
            )?;
            Checkpoint::Differs
        };
        let mut result = Self {
            decision: if findings.is_empty() {
                Decision::Accepted
            } else {
                Decision::Rejected
            },
            integrity: Dimension::Meets,
            cryptographic_validity: Dimension::Meets,
            deployment_trust: Dimension::Meets,
            visibility: Dimension::Meets,
            sealed_content: Dimension::Meets,
            checkpoint,
            findings,
        };
        for finding in &result.findings {
            match finding.code {
                Code::SegmentRequired
                | Code::SegmentNotIntact
                | Code::CommittedHistoryDetached
                | Code::UncommittedTail
                | Code::EndNotAuthenticatedCommit
                | Code::ContentLeftOut => result.integrity = Dimension::DoesNotMeet,
                Code::RequiredSignatureMissing => {
                    result.cryptographic_validity = Dimension::DoesNotMeet;
                }
                Code::SegmentNotAuthenticated | Code::RequiredSignerNotTrusted => {
                    result.deployment_trust = Dimension::DoesNotMeet;
                }
                Code::VisibilityIncomplete
                | Code::SuppressNotFolded
                | Code::UnauthenticatedSuppress => result.visibility = Dimension::DoesNotMeet,
                Code::SealedContentUnopened => result.sealed_content = Dimension::DoesNotMeet,
                Code::CheckpointMismatch => {}
                refusal => return Self::refuse(refusal),
            }
        }
        Ok(result)
    }

    /// Write the deterministic CBOR `secure_acceptance` record.
    /// # Errors
    /// Propagates writer failures.
    pub fn write(&self, out: &mut impl Write) -> io::Result<()> {
        out.write_all(&[0x88, self.decision as u8])?;
        for value in [
            self.integrity,
            self.cryptographic_validity,
            self.deployment_trust,
            self.visibility,
            self.sealed_content,
        ] {
            out.write_all(&[0x81, value as u8])?;
        }
        out.write_all(&[0x81, self.checkpoint as u8])?;
        head::write_head(out, head::ARRAY, self.findings.len() as u64)?;
        for finding in &self.findings {
            out.write_all(&[0x83, finding.code as u8])?;
            write_option(out, finding.segment, |w, n| {
                head::write_head(w, head::UNSIGNED, n)
            })?;
            write_option(out, finding.key_id.as_ref(), |w, id| {
                head::write_bytes(w, id)
            })?;
        }
        Ok(())
    }
}

/// Evidence bound to the bytes of a single reader invocation or stream.
/// Constructed only through the whole and incremental readers.
#[derive(Debug)]
pub struct Observation<'a> {
    access: Access,
    identity: ObjectIdentity,
    policy: Policy<'a>,
    findings: Result<Vec<Finding>, Code>,
}

/// A strict-acceptance observation and the native read result produced by the
/// same whole or forward session.
#[derive(Debug)]
pub struct Observed<'a, R> {
    observation: Observation<'a>,
    read_result: R,
}

impl<'a, R> Observed<'a, R> {
    pub(in crate::v2) const fn new(observation: Observation<'a>, read_result: R) -> Self {
        Self {
            observation,
            read_result,
        }
    }

    /// The native whole-read result or forward stream point bound to this observation.
    #[must_use]
    pub const fn read_result(&self) -> &R {
        &self.read_result
    }

    pub(in crate::v2) fn into_read_result(self) -> R {
        self.read_result
    }

    // The exact P7 checkpoint message for a complete observation with a
    // fixed-length expected checkpoint and no separate candidate.
    pub(in crate::v2) fn checkpoint_length(&self) -> Option<u64> {
        self.observation.findings.as_ref().ok()?;
        let policy = self.observation.policy;
        let keys = policy.required_key_ids.len() as u64;
        let algorithms = policy.acceptable_algorithms;
        let head = |n| head::head_len(n) as u64;
        Some(
            4 + head(keys)
                + 34 * keys
                + head(algorithms.len() as u64)
                + algorithms.iter().map(|&code| head(code)).sum::<u64>()
                + 4
                + 34,
        )
    }

    /// The exact-byte acceptance evidence bound to the native read result.
    #[must_use]
    pub const fn observation(&self) -> &Observation<'a> {
        &self.observation
    }

    /// The access mode and forward end state of this observation.
    #[must_use]
    pub const fn access(&self) -> Access {
        self.observation.access()
    }

    /// Exact identity computed by the reader.
    #[must_use]
    pub const fn identity(&self) -> ObjectIdentity {
        self.observation.identity()
    }

    /// Judge the observed object while retaining its native read result for inspection.
    /// # Errors
    /// Returns an allocation failure if a required finding cannot be retained.
    pub fn judge(
        &self,
        candidate: Option<&[u8]>,
        expected: &[u8],
    ) -> Result<Acceptance, TryReserveError> {
        self.observation.judge(candidate, expected)
    }
}

/// Access and end declaration under which the reader produced its evidence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// A whole-input read.
    Whole,
    /// A forward observation at the recorded byte position.
    Forward {
        /// The reader reached the declared end of its input.
        end: bool,
    },
}

impl Observation<'_> {
    /// The access mode and forward end state of this observation.
    #[must_use]
    pub const fn access(&self) -> Access {
        self.access
    }

    /// Exact identity computed by the reader.
    #[must_use]
    pub const fn identity(&self) -> ObjectIdentity {
        self.identity
    }

    /// Compare the observed object to an externally issued checkpoint. When the
    /// caller supplies a separate candidate, its identity must match the read.
    /// # Errors
    /// Returns an allocation failure if a required finding cannot be retained.
    pub fn judge(
        &self,
        candidate: Option<&[u8]>,
        expected: &[u8],
    ) -> Result<Acceptance, TryReserveError> {
        if let Some(code) = input_refusal(
            !matches!(&self.findings, Err(Code::PolicyInvalid)),
            expected,
        ) {
            return Acceptance::refuse(code);
        }
        if self.access == (Access::Forward { end: false }) {
            return Acceptance::refuse(Code::InputNotComplete);
        }
        if let Some(bytes) = candidate {
            if bytes.len() as u64 != self.identity.length {
                return Acceptance::refuse(Code::InputNotComplete);
            }
            if blake3::hash(bytes).as_bytes() != &self.identity.digest {
                return Acceptance::refuse(Code::ObservationNotBound);
            }
        }
        match &self.findings {
            Ok(findings) => {
                let mut retained = Vec::new();
                retained.try_reserve_exact(findings.len())?;
                retained.extend_from_slice(findings);
                Acceptance::judge(
                    retained,
                    self.policy.checkpoint(&self.identity.digest) == expected,
                )
            }
            Err(code) => Acceptance::refuse(*code),
        }
    }
}

fn input_refusal(valid_policy: bool, checkpoint: &[u8]) -> Option<Code> {
    if !valid_policy {
        Some(Code::PolicyInvalid)
    } else if checkpoint.len() != 32 {
        Some(Code::CheckpointInvalid)
    } else {
        None
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct KeyCoverage {
    valid: u64,
    trusted: u64,
}

#[derive(Debug, Default)]
pub(in crate::v2) struct Segment {
    ordinal: u64,
    offset: u64,
    intact: bool,
    anchored: u64,
    ordinary: u64,
    counted: u64,
    run_first: u64,
    run_counted: u64,
    committed: u64,
    committed_counted: u64,
    authenticated: u64,
    fully_authenticated: bool,
}

impl Segment {
    pub(in crate::v2) const fn has_ordinary_index(&self) -> bool {
        self.ordinary > self.counted
    }

    pub(in crate::v2) fn settled_frame(&mut self, committed: bool, authenticated: u64) {
        if committed {
            self.committed = self.ordinary;
            self.committed_counted = self.counted;
        }
        self.authenticated = authenticated;
        self.fully_authenticated = super::Authenticity::from_counts(authenticated, self.counted)
            == super::Authenticity::Authenticated;
    }

    pub(in crate::v2) fn summaries(
        &mut self,
        committed: u64,
        authenticated: u64,
        fully_authenticated: bool,
    ) {
        self.committed = committed;
        if committed == self.ordinary {
            self.committed_counted = self.counted;
        }
        self.authenticated = authenticated;
        self.fully_authenticated = fully_authenticated;
    }
}

#[derive(Debug)]
pub(in crate::v2) struct Evidence<'a> {
    policy: Policy<'a>,
    pub(in crate::v2) valid_policy: bool,
    current: Option<Segment>,
    keys: Vec<KeyCoverage>,
    findings: Vec<Finding>,
    contiguous: bool,
}

impl<'a> Evidence<'a> {
    pub(in crate::v2) fn new(policy: Policy<'a>) -> Self {
        Self {
            policy,
            valid_policy: policy.valid(),
            current: None,
            keys: Vec::new(),
            findings: Vec::new(),
            contiguous: true,
        }
    }

    pub(in crate::v2) fn open(
        &mut self,
        ordinal: u64,
        offset: u64,
        readable: bool,
    ) -> Result<(), TryReserveError> {
        if !self.valid_policy || !self.contiguous {
            return Ok(());
        }
        self.contiguous &= self
            .current
            .as_ref()
            .map_or(ordinal == 0 && offset == 0, |s| {
                ordinal == s.ordinal + 1 && offset > s.offset
            });
        self.close()?;
        if self.keys.is_empty() {
            self.keys
                .try_reserve_exact(self.policy.required_key_ids.len())?;
            self.keys
                .resize(self.policy.required_key_ids.len(), KeyCoverage::default());
        } else {
            self.keys.fill(KeyCoverage::default());
        }
        self.current = Some(Segment {
            ordinal,
            offset,
            intact: readable,
            ..Segment::default()
        });
        Ok(())
    }

    pub(in crate::v2) fn damage(&mut self) {
        if let Some(seg) = &mut self.current {
            seg.intact = false;
        }
    }

    pub(in crate::v2) fn gap(&mut self) {
        self.contiguous = false;
    }

    pub(in crate::v2) fn frame(
        &mut self,
        class: FrameClass,
        link: LinkState,
        detached: bool,
        intact: bool,
        signatures: &[SignatureCheck],
    ) {
        let Some(seg) = &mut self.current else {
            return;
        };
        if class == FrameClass::Transparent {
            return;
        }
        seg.intact &= intact && link != LinkState::Broken;
        if class == FrameClass::NoIdentifier {
            return;
        }
        let position = seg.ordinary;
        let count_before = seg.counted;
        seg.ordinary += 1;
        seg.counted += u64::from(class == FrameClass::Counted);
        if seg.ordinary == seg.committed {
            seg.committed_counted = seg.counted;
        }
        if detached {
            seg.run_first = position;
            seg.run_counted = count_before;
        }
        if link == LinkState::Broken {
            seg.run_first = seg.ordinary;
            seg.run_counted = seg.counted;
            return;
        }
        if !detached && seg.anchored == position {
            seg.anchored += 1;
        }
        // All nonempty P6 intervals in this run have the same start and their
        // ends increase. A key can extend its prefix only if it covers all
        // counted positions before this run. Index-only gaps need no signature.
        for sig in signatures {
            if sig.status != SignatureStatus::Valid
                || sig.coverage_first != seg.run_first
                || sig.coverage_end != seg.ordinary
                || !self.policy.acceptable_algorithms.contains(&sig.algorithm)
            {
                continue;
            }
            if let Ok(at) = self.policy.required_key_ids.binary_search(&sig.key_id)
                && let Some(key) = self.keys.get_mut(at)
            {
                if key.valid >= seg.run_counted {
                    key.valid = seg.counted;
                }
                if sig.authenticated && key.trusted >= seg.run_counted {
                    key.trusted = seg.counted;
                }
            }
        }
    }

    fn record(
        &mut self,
        code: Code,
        segment: Option<u64>,
        key_id: Option<Digest>,
    ) -> Result<(), TryReserveError> {
        push(
            &mut self.findings,
            Finding {
                code,
                segment,
                key_id,
            },
        )
    }

    fn close(&mut self) -> Result<(), TryReserveError> {
        let Some(s) = self.current.take() else {
            return Ok(());
        };
        let ordinal = Some(s.ordinal);
        for (failed, code) in [
            (!s.intact, Code::SegmentNotIntact),
            (s.anchored < s.committed, Code::CommittedHistoryDetached),
            (
                !s.fully_authenticated || s.authenticated != s.committed_counted,
                Code::SegmentNotAuthenticated,
            ),
            (s.counted > s.committed_counted, Code::UncommittedTail),
        ] {
            if failed {
                self.record(code, ordinal, None)?;
            }
        }
        let required = s.committed_counted;
        for (key, coverage) in self.policy.required_key_ids.iter().zip(&self.keys) {
            if coverage.valid < required {
                push(
                    &mut self.findings,
                    Finding {
                        code: Code::RequiredSignatureMissing,
                        segment: ordinal,
                        key_id: Some(*key),
                    },
                )?;
            }
            if coverage.trusted < required {
                push(
                    &mut self.findings,
                    Finding {
                        code: Code::RequiredSignerNotTrusted,
                        segment: ordinal,
                        key_id: Some(*key),
                    },
                )?;
            }
        }
        Ok(())
    }

    pub(in crate::v2) fn segment(&mut self) -> Option<&mut Segment> {
        self.current.as_mut()
    }

    pub(in crate::v2) fn refuse(
        self,
        identity: ObjectIdentity,
        access: Access,
        code: Code,
    ) -> Observation<'a> {
        Observation {
            identity,
            access,
            policy: self.policy,
            findings: Err(if self.valid_policy {
                code
            } else {
                Code::PolicyInvalid
            }),
        }
    }

    pub(in crate::v2) fn finish(
        mut self,
        identity: ObjectIdentity,
        access: Access,
        end: FileEnd,
        left_out: u64,
        visibility: Visibility,
        refusal: Option<Code>,
    ) -> Result<Observation<'a>, TryReserveError> {
        let missing = self.current.is_none();
        let complete = self.contiguous
            && self
                .current
                .as_ref()
                .map_or(identity.length == 0, |s| s.offset < identity.length);
        let refusal = if self.valid_policy {
            refusal.or_else(|| (!complete).then_some(Code::InputNotComplete))
        } else {
            Some(Code::PolicyInvalid)
        };
        let findings = if let Some(code) = refusal {
            Err(code)
        } else {
            self.close()?;
            if missing {
                self.record(Code::SegmentRequired, None, None)?;
            }
            if end != FileEnd::AtAuthenticatedCommit {
                self.record(Code::EndNotAuthenticatedCommit, None, None)?;
            }
            if left_out != 0 {
                self.record(Code::ContentLeftOut, None, None)?;
            }
            let unauthenticated = match visibility {
                Visibility::Complete {
                    unauthenticated_suppress,
                } => unauthenticated_suppress,
                Visibility::Incomplete {
                    unfolded_suppress,
                    unopened_sealed,
                    unauthenticated_suppress,
                } => {
                    self.record(Code::VisibilityIncomplete, None, None)?;
                    if unopened_sealed != 0 {
                        self.record(Code::SealedContentUnopened, None, None)?;
                    }
                    if unfolded_suppress != 0 {
                        self.record(Code::SuppressNotFolded, None, None)?;
                    }
                    unauthenticated_suppress
                }
            };
            if unauthenticated != 0 {
                self.record(Code::UnauthenticatedSuppress, None, None)?;
            }
            Ok(self.findings)
        };
        Ok(Observation {
            identity,
            access,
            policy: self.policy,
            findings,
        })
    }
}
