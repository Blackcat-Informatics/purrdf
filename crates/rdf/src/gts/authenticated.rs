// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Caller-pinned authenticated GTS import.

use std::fmt;
use std::sync::Arc;

use purrdf_gts::cose::{Algorithm, VerifyingKeyRef, composite};
use purrdf_gts::reader::{self, GtsReadLimitError, GtsReadLimits, ReadOptions};
use purrdf_gts::v2::{
    Authenticity, FileEnd, HeldKey, Line, RdfGraph, ReadGraph, ReadLimits, SignatureInputs,
    SignatureStatus, Visibility, detect_generation_with_capacity,
    read_with_limits_and_signature_inputs,
};
use purrdf_gts::verify::{
    SignatureKeyring, VerificationKey, verify_file_with_keyring_and_limits_v1,
};
use purrdf_hash::error::NativeError;
use purrdf_lex::allocation::{Admission, Memory, Resident, retain_native_cause};

use crate::{RdfDataset, RdfDiagnostic, RdfEnvelope};

use super::{dataset_from_gts_v2_fold_with_losses, has_gts_v2_opener};

/// Public-key algorithm accepted by authenticated GTS import.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum AuthenticatedGtsKeyAlgorithmV1 {
    /// Ed25519 public-key bytes.
    Ed25519,
    /// ML-DSA-65 plus Ed25519 composite public-key bytes.
    Composite,
}

/// Caller-pinned public key, independent of either GTS generation's wire shape.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthenticatedGtsKeyV1 {
    key_id: Vec<u8>,
    algorithm: AuthenticatedGtsKeyAlgorithmV1,
    public_key: Vec<u8>,
}

impl AuthenticatedGtsKeyV1 {
    /// Construct a pinned key from its exact identifier and encoded public material.
    #[must_use]
    pub fn new(
        key_id: impl Into<Vec<u8>>,
        algorithm: AuthenticatedGtsKeyAlgorithmV1,
        public_key: impl Into<Vec<u8>>,
    ) -> Self {
        Self {
            key_id: key_id.into(),
            algorithm,
            public_key: public_key.into(),
        }
    }

    /// Copy borrowed identifier and public-key bytes through fallible storage admission.
    ///
    /// # Errors
    /// Returns the typed physical storage refusal before publishing a partial key.
    pub fn try_from_slices(
        key_id: &[u8],
        algorithm: AuthenticatedGtsKeyAlgorithmV1,
        public_key: &[u8],
    ) -> Result<Self, RdfDiagnostic> {
        Self::try_from_slices_with(
            key_id,
            algorithm,
            public_key,
            &mut Memory::new(&mut Resident),
        )
    }

    /// Copy borrowed key spans through the caller's storage account.
    ///
    /// # Errors
    /// Returns the typed storage refusal before publishing a partial key.
    pub fn try_from_slices_with<S: Admission + ?Sized>(
        key_id: &[u8],
        algorithm: AuthenticatedGtsKeyAlgorithmV1,
        public_key: &[u8],
        memory: &mut Memory<'_, S>,
    ) -> Result<Self, RdfDiagnostic> {
        memory.try_scope(|memory| {
            Ok(Self::new(
                memory.collect(key_id.iter().copied())?,
                algorithm,
                memory.collect(public_key.iter().copied())?,
            ))
        })
    }

    /// Fallibly copy one admitted key for an owning host policy.
    ///
    /// # Errors
    /// Returns the typed physical storage refusal before publishing a partial copy.
    pub fn try_clone(&self) -> Result<Self, RdfDiagnostic> {
        self.try_clone_with(&mut Memory::new(&mut Resident))
    }

    fn try_clone_with<S: Admission + ?Sized>(
        &self,
        memory: &mut Memory<'_, S>,
    ) -> Result<Self, RdfDiagnostic> {
        Self::try_from_slices_with(&self.key_id, self.algorithm, &self.public_key, memory)
    }

    /// Exact identifier resolved by signature records.
    #[must_use]
    pub fn key_id(&self) -> &[u8] {
        &self.key_id
    }

    /// Public-key algorithm.
    #[must_use]
    pub const fn algorithm(&self) -> AuthenticatedGtsKeyAlgorithmV1 {
        self.algorithm
    }

    /// Encoded public-key bytes.
    #[must_use]
    pub fn public_key(&self) -> &[u8] {
        &self.public_key
    }
}

/// Signature acceptance law for authenticated import.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum AuthenticatedGtsSignaturePolicyV1 {
    /// Every signature must resolve to caller-pinned key material and verify;
    /// every visible segment must be fully authenticated. Generation 1 accepts
    /// exactly one segment because its independent segment heads do not bind a
    /// multi-segment file's membership or order.
    RequireAllTrusted,
}

/// Complete caller policy for authenticated GTS import.
#[derive(Clone, Debug)]
pub struct AuthenticatedGtsPolicyV1 {
    trusted_keys: Vec<AuthenticatedGtsKeyV1>,
    verification_keys: Vec<VerificationKey>,
    expected_head: [u8; 32],
    signature_policy: AuthenticatedGtsSignaturePolicyV1,
    limits: ReadLimits,
}

impl AuthenticatedGtsPolicyV1 {
    /// Construct and admit an explicit V1 import policy.
    ///
    /// # Errors
    /// Rejects empty or duplicate key identifiers, malformed public material,
    /// and any unbounded resource dimension.
    pub fn new(
        trusted_keys: Vec<AuthenticatedGtsKeyV1>,
        expected_head: [u8; 32],
        signature_policy: AuthenticatedGtsSignaturePolicyV1,
        limits: ReadLimits,
    ) -> Result<Self, RdfDiagnostic> {
        Self::new_with_memory(
            trusted_keys,
            expected_head,
            signature_policy,
            limits,
            &mut Memory::new(&mut Resident),
        )
    }

    fn new_with_memory<S: Admission + ?Sized>(
        trusted_keys: Vec<AuthenticatedGtsKeyV1>,
        expected_head: [u8; 32],
        signature_policy: AuthenticatedGtsSignaturePolicyV1,
        limits: ReadLimits,
        memory: &mut Memory<'_, S>,
    ) -> Result<Self, RdfDiagnostic> {
        if trusted_keys.is_empty() {
            return Err(policy_error(
                memory,
                "gts-authenticated-no-trusted-keys",
                "authenticated GTS import requires at least one caller-pinned key",
            ));
        }
        if !limits.is_finite() {
            return Err(policy_error(
                memory,
                "gts-authenticated-unbounded-limits",
                "authenticated GTS import V1 requires finite ceilings in every read-limit dimension",
            ));
        }
        for (index, key) in trusted_keys.iter().enumerate() {
            if key.key_id.is_empty() {
                return Err(invalid_key(
                    memory,
                    index,
                    "key identifier must not be empty",
                ));
            }
            if trusted_keys[..index]
                .iter()
                .any(|earlier| earlier.key_id == key.key_id)
            {
                return Err(invalid_key(
                    memory,
                    index,
                    "key identifier duplicates an earlier caller-pinned key",
                ));
            }
        }
        let mut verification_keys = Vec::new();
        memory.reserve(&mut verification_keys, trusted_keys.len())?;
        for (index, key) in trusted_keys.iter().enumerate() {
            let verification_key = admit_verification_key_v1(key, index, memory)?;
            memory.push(&mut verification_keys, verification_key)?;
        }
        Ok(Self {
            trusted_keys,
            verification_keys,
            expected_head,
            signature_policy,
            limits,
        })
    }

    /// Caller-pinned key set.
    #[must_use]
    pub fn trusted_keys(&self) -> &[AuthenticatedGtsKeyV1] {
        &self.trusted_keys
    }

    /// Required final chain head. Generation 1 accepts exactly one visible segment.
    #[must_use]
    pub const fn expected_head(&self) -> &[u8; 32] {
        &self.expected_head
    }

    /// Required signature law.
    #[must_use]
    pub const fn signature_policy(&self) -> AuthenticatedGtsSignaturePolicyV1 {
        self.signature_policy
    }

    /// Finite whole-read limits for generation detection and the selected reader.
    #[must_use]
    pub const fn limits(&self) -> ReadLimits {
        self.limits
    }
}

/// Translate the generation-one host limit record into the shared authenticated policy.
///
/// The complete encoded-input ceiling is enforced before dispatch. Aggregate decoded
/// bytes and items bind the generation-two materializer, and `rows` bounds its visible
/// resolved RDF rows before dataset publication. The remaining fields retain their exact
/// generation-one meanings.
#[must_use]
pub fn authenticated_gts_read_limits_v1(first_generation: GtsReadLimits) -> ReadLimits {
    let mut limits = ReadLimits::default();
    limits.first_generation = first_generation;
    let total = first_generation.total_decoded_bytes as u64;
    limits.second_generation.payload.decoded_bytes_per_read = total;
    limits.second_generation.formed_bytes = total;
    limits.second_generation.rebuilt_bytes = total;
    limits.second_generation.items = first_generation.items as u64;
    limits
}

/// GTS generation selected by the authenticated reader.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum AuthenticatedGtsGenerationV1 {
    /// Map-based GTS v1.
    One,
    /// Segmented GTS v2.
    Two,
}

impl AuthenticatedGtsGenerationV1 {
    /// Stable lowercase GTS wire-generation label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::One => "v1",
            Self::Two => "v2",
        }
    }

    /// Stable numeric GTS wire-generation code.
    #[must_use]
    pub const fn code(self) -> u32 {
        match self {
            Self::One => 1,
            Self::Two => 2,
        }
    }
}

/// Authentication evidence established before a dataset is published.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthenticatedGtsEvidenceV1 {
    generation: AuthenticatedGtsGenerationV1,
    observed_head: [u8; 32],
    signatures: usize,
    authenticated_segments: usize,
    trusted_keys_supplied: usize,
}

/// Generation 2 transport records omitted by RDF projection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AuthenticatedGtsV2LossSummaryV1 {
    segments: usize,
    blobs: usize,
    signatures: usize,
    typed_values: usize,
    bindings: usize,
    suppressions: usize,
    annotation_multiplicities: usize,
}

impl AuthenticatedGtsV2LossSummaryV1 {
    /// Segment framing and authentication summaries.
    #[must_use]
    pub const fn segments(&self) -> usize {
        self.segments
    }

    /// Inline and external blob declarations.
    #[must_use]
    pub const fn blobs(&self) -> usize {
        self.blobs
    }

    /// Retained signature-check records.
    #[must_use]
    pub const fn signatures(&self) -> usize {
        self.signatures
    }

    /// Typed value definitions.
    #[must_use]
    pub const fn typed_values(&self) -> usize {
        self.typed_values
    }

    /// Transport bindings.
    #[must_use]
    pub const fn bindings(&self) -> usize {
        self.bindings
    }

    /// Suppression records applied to visible RDF.
    #[must_use]
    pub const fn suppressions(&self) -> usize {
        self.suppressions
    }

    /// Annotation rows whose multiplicity exceeds RDF set semantics.
    #[must_use]
    pub const fn annotation_multiplicities(&self) -> usize {
        self.annotation_multiplicities
    }
}

/// Projection losses retained by the authenticated engine pass.
#[derive(Debug)]
pub struct AuthenticatedGtsLossesV1 {
    envelope: RdfEnvelope,
    second_generation: Option<AuthenticatedGtsV2LossSummaryV1>,
}

impl AuthenticatedGtsLossesV1 {
    /// Existing generation 1 envelope and either generation's RDF projection losses.
    #[must_use]
    pub const fn envelope(&self) -> &RdfEnvelope {
        &self.envelope
    }

    /// Generation 2 transport-loss counts, absent for generation 1.
    #[must_use]
    pub const fn second_generation(&self) -> Option<AuthenticatedGtsV2LossSummaryV1> {
        self.second_generation
    }
}

impl AuthenticatedGtsEvidenceV1 {
    /// Selected wire generation.
    #[must_use]
    pub const fn generation(&self) -> AuthenticatedGtsGenerationV1 {
        self.generation
    }

    /// Final checked chain head.
    #[must_use]
    pub fn observed_head(&self) -> &[u8] {
        &self.observed_head
    }

    /// Signatures verified under caller-pinned key material.
    #[must_use]
    pub const fn signatures(&self) -> usize {
        self.signatures
    }

    /// Fully authenticated segments.
    #[must_use]
    pub const fn authenticated_segments(&self) -> usize {
        self.authenticated_segments
    }

    /// Caller key entries supplied to the verification engine.
    #[must_use]
    pub const fn trusted_keys_supplied(&self) -> usize {
        self.trusted_keys_supplied
    }
}

/// Dataset and evidence produced atomically by authenticated import.
#[derive(Debug)]
#[non_exhaustive]
pub struct AuthenticatedGtsImportV1 {
    dataset: Arc<RdfDataset>,
    evidence: AuthenticatedGtsEvidenceV1,
    losses: AuthenticatedGtsLossesV1,
}

impl AuthenticatedGtsImportV1 {
    /// Frozen dataset, available only after every V1 policy check passes.
    #[must_use]
    pub const fn dataset(&self) -> &Arc<RdfDataset> {
        &self.dataset
    }

    /// Authentication evidence established for the accepted bytes.
    #[must_use]
    pub const fn evidence(&self) -> &AuthenticatedGtsEvidenceV1 {
        &self.evidence
    }

    /// Loss information produced by the same authenticated projection.
    #[must_use]
    pub const fn losses(&self) -> &AuthenticatedGtsLossesV1 {
        &self.losses
    }

    /// Consume the carrier into its dataset and evidence.
    #[must_use]
    pub fn into_parts(self) -> (Arc<RdfDataset>, AuthenticatedGtsEvidenceV1) {
        (self.dataset, self.evidence)
    }

    /// Consume the carrier without discarding its authenticated projection losses.
    #[must_use]
    pub fn into_parts_with_losses(
        self,
    ) -> (
        Arc<RdfDataset>,
        AuthenticatedGtsEvidenceV1,
        AuthenticatedGtsLossesV1,
    ) {
        (self.dataset, self.evidence, self.losses)
    }
}

/// Authenticate and import a GTS v1 or v2 artifact under one caller policy.
///
/// Embedded keys are never consulted. Every signature is resolved only against
/// `policy.trusted_keys`, and RDF projection happens only after signature,
/// expected-state, completeness and read-limit checks succeed.
///
/// # Errors
/// Returns a typed native diagnostic for malformed key material, missing or
/// untrusted signatures, incomplete input, state mismatch, resource refusal or
/// RDF admission failure. No dataset is returned on any failure.
pub fn authenticated_import_gts_v1(
    bytes: &[u8],
    policy: &AuthenticatedGtsPolicyV1,
) -> Result<AuthenticatedGtsImportV1, RdfDiagnostic> {
    authenticated_import_gts_v1_with_memory(bytes, policy, &mut Memory::new(&mut Resident))
}

fn authenticated_import_gts_v1_with_memory<S: Admission + ?Sized>(
    bytes: &[u8],
    policy: &AuthenticatedGtsPolicyV1,
    memory: &mut Memory<'_, S>,
) -> Result<AuthenticatedGtsImportV1, RdfDiagnostic> {
    match policy.signature_policy {
        AuthenticatedGtsSignaturePolicyV1::RequireAllTrusted => {}
    }
    if bytes.len() > policy.limits.first_generation.encoded_input_bytes {
        return Err(policy_error_cause(
            memory,
            "gts-authenticated-read-limit",
            "authenticated GTS input exceeds its complete encoded-byte ceiling",
            GtsReadLimitError::input(bytes.len(), policy.limits.first_generation),
        ));
    }
    if has_gts_v2_opener(bytes) {
        import_v2(bytes, policy, memory)
    } else {
        detect_generation_with_capacity(bytes, policy.limits.detection).map_err(|cause| {
            policy_error_cause(
                memory,
                "gts-authenticated-read-limit",
                "GTS generation detection exceeded its read limits",
                cause,
            )
        })?;
        import_v1(bytes, policy, memory)
    }
}

fn import_v1<S: Admission + ?Sized>(
    bytes: &[u8],
    policy: &AuthenticatedGtsPolicyV1,
    memory: &mut Memory<'_, S>,
) -> Result<AuthenticatedGtsImportV1, RdfDiagnostic> {
    let expected_head = &policy.expected_head;
    let keyring = PolicyKeyring {
        keys: &policy.trusted_keys,
        verification: &policy.verification_keys,
    };
    let covered =
        verify_file_with_keyring_and_limits_v1(bytes, &keyring, policy.limits.first_generation)
            .map_err(|cause| {
                policy_error_cause(
                    memory,
                    "gts-authenticated-read-limit",
                    "GTS v1 authentication exceeded its read limits",
                    cause,
                )
            })?;
    let verification = covered.verification();
    if !verification.ok || verification.signed == 0 || verification.valid != verification.signed {
        return Err(policy_error_list(
            memory,
            "gts-authenticated-signature-policy",
            "GTS v1 signatures do not satisfy the caller-pinned policy",
            &verification.errors,
        ));
    }
    if covered.visible_segments() == 0 || !covered.has_complete_segment_coverage() {
        return Err(policy_error(
            memory,
            "gts-authenticated-segment-policy",
            "every visible GTS v1 segment head must carry a valid caller-pinned signature",
        ));
    }
    if covered.visible_segments() != 1 {
        return Err(policy_error(
            memory,
            "gts-authenticated-snapshot-policy",
            "authenticated GTS v1 input must contain exactly one visible segment because independent segment heads do not bind membership or order",
        ));
    }
    let graph = reader::read_with_limits(
        bytes,
        ReadOptions::new(true, Some(expected_head)),
        policy.limits.first_generation,
    )
    .map_err(|cause| {
        policy_error_cause(
            memory,
            "gts-authenticated-read-limit",
            "GTS v1 expected-head replay exceeded its read limits",
            cause,
        )
    })?;
    if !graph.diagnostics.is_empty() {
        return Err(policy_error_list(
            memory,
            "gts-authenticated-state",
            "GTS v1 expected-head replay failed",
            &graph.diagnostics,
        ));
    }
    let observed_head: [u8; 32] = graph
        .segment_heads
        .last()
        .ok_or_else(|| {
            policy_error(
                memory,
                "gts-authenticated-missing-head",
                "GTS v1 input has no checked segment head",
            )
        })?
        .as_slice()
        .try_into()
        .map_err(|_| {
            policy_error(
                memory,
                "gts-authenticated-invalid-head",
                "GTS v1 final head must contain exactly 32 bytes",
            )
        })?;
    if &observed_head != expected_head {
        return Err(policy_error(
            memory,
            "gts-authenticated-head-mismatch",
            "GTS v1 final head differs from the caller-pinned head",
        ));
    }
    let authenticated_segments = covered.authenticated_segments();
    let bundle = crate::import_gts_graph(graph)?;
    Ok(AuthenticatedGtsImportV1 {
        dataset: bundle.dataset,
        evidence: AuthenticatedGtsEvidenceV1 {
            generation: AuthenticatedGtsGenerationV1::One,
            observed_head,
            signatures: verification.valid,
            authenticated_segments,
            trusted_keys_supplied: policy.trusted_keys.len(),
        },
        losses: AuthenticatedGtsLossesV1 {
            envelope: bundle.envelope,
            second_generation: None,
        },
    })
}

struct PolicyKeyring<'a> {
    keys: &'a [AuthenticatedGtsKeyV1],
    verification: &'a [VerificationKey],
}

impl SignatureKeyring for PolicyKeyring<'_> {
    fn resolve(&self, kid: Option<&[u8]>, _algorithm: Algorithm) -> Option<VerifyingKeyRef<'_>> {
        let kid = kid?;
        self.keys
            .iter()
            .zip(self.verification)
            .find_map(|(key, verification)| (key.key_id == kid).then(|| verification.as_ref()))
    }
}

fn admit_verification_key_v1<S: Admission + ?Sized>(
    key: &AuthenticatedGtsKeyV1,
    index: usize,
    memory: &mut Memory<'_, S>,
) -> Result<VerificationKey, RdfDiagnostic> {
    match key.algorithm {
        AuthenticatedGtsKeyAlgorithmV1::Ed25519 => {
            let bytes: &[u8; purrdf_ed25519::PUBLIC_KEY_LENGTH] =
                key.public_key.as_slice().try_into().map_err(|_| {
                    invalid_key(memory, index, "Ed25519 public key must contain 32 bytes")
                })?;
            purrdf_ed25519::VerifyingKey::from_bytes(bytes)
                .map(VerificationKey::Ed25519)
                .map_err(|cause| {
                    policy_error_cause(
                        memory,
                        "gts-authenticated-invalid-key",
                        format_args!("caller-pinned GTS public key {index} is invalid"),
                        cause,
                    )
                })
        }
        AuthenticatedGtsKeyAlgorithmV1::Composite => {
            composite::VerifyingKey::from_bytes(&key.public_key)
                .map_err(|cause| {
                    policy_error_cause(
                        memory,
                        "gts-authenticated-invalid-key",
                        format_args!("caller-pinned GTS public key {index} is invalid"),
                        cause,
                    )
                })
                .and_then(|key| {
                    memory
                        .boxed(key)
                        .map(VerificationKey::Composite)
                        .map_err(RdfDiagnostic::from)
                })
        }
    }
}

fn import_v2<S: Admission + ?Sized>(
    bytes: &[u8],
    policy: &AuthenticatedGtsPolicyV1,
    memory: &mut Memory<'_, S>,
) -> Result<AuthenticatedGtsImportV1, RdfDiagnostic> {
    for (index, key) in policy.trusted_keys.iter().enumerate() {
        if key.algorithm != AuthenticatedGtsKeyAlgorithmV1::Composite {
            return Err(invalid_key(
                memory,
                index,
                "GTS v2 requires an ML-DSA-65 and Ed25519 composite key",
            ));
        }
        let key_id: [u8; 32] = key.key_id.as_slice().try_into().map_err(|_| {
            invalid_key(memory, index, "GTS v2 key identifier must contain 32 bytes")
        })?;
        let held_key = HeldKey {
            key_id,
            algorithm: 2,
            public_key: &key.public_key,
        };
        if !held_key.identifier_matches_material() {
            return Err(invalid_key(
                memory,
                index,
                "GTS v2 key identifier does not match its algorithm and public key",
            ));
        }
    }
    let mut trusted = Vec::new();
    let mut held = Vec::new();
    memory.reserve(&mut trusted, policy.trusted_keys.len())?;
    memory.reserve(&mut held, policy.trusted_keys.len())?;
    for key in &policy.trusted_keys {
        let key_id: [u8; 32] = key.key_id.as_slice().try_into().map_err(|_| {
            policy_error(
                memory,
                "gts-authenticated-invalid-key",
                "an admitted GTS v2 key identifier changed length",
            )
        })?;
        memory.push(&mut trusted, key_id)?;
        memory.push(
            &mut held,
            HeldKey {
                key_id,
                algorithm: 2,
                public_key: &key.public_key,
            },
        )?;
    }
    let inputs = SignatureInputs::new(trusted, held);
    let ReadGraph::Second(graph) =
        read_with_limits_and_signature_inputs(bytes, policy.limits, &inputs).map_err(|cause| {
            policy_error_cause(
                memory,
                "gts-authenticated-read",
                "GTS v2 authenticated read failed",
                cause,
            )
        })?
    else {
        return Err(policy_error(
            memory,
            "gts-authenticated-generation",
            "GTS v2 dispatch selected a generation 1 graph",
        ));
    };
    if graph.framing_tail.is_some() {
        let Err(cause) = graph.into_complete_rdf() else {
            return Err(policy_error(
                memory,
                "gts-authenticated-incomplete",
                "GTS v2 reader accepted a complete fold with a retained framing tail",
            ));
        };
        return Err(policy_error_cause(
            memory,
            "gts-authenticated-incomplete",
            "GTS v2 input cannot publish a complete RDF fold",
            cause,
        ));
    }
    if graph.end != FileEnd::AtAuthenticatedCommit {
        return Err(policy_error_detail_display(
            memory,
            "gts-authenticated-state",
            "GTS v2 input must end exactly at an authenticated commit",
            format_args!("observed end state: {:?}", graph.end),
        ));
    }
    if !graph.lineage_findings.is_empty() {
        return Err(policy_error(
            memory,
            "gts-authenticated-lineage",
            "GTS v2 segment lineage does not form one checked chain",
        ));
    }
    let signature_count = graph
        .signatures
        .iter()
        .map(|frame| frame.checks.len())
        .sum::<usize>();
    if signature_count == 0
        || graph
            .signatures
            .iter()
            .flat_map(|frame| &frame.checks)
            .any(|check| check.status != SignatureStatus::Valid || !check.authenticated)
    {
        return Err(policy_error(
            memory,
            "gts-authenticated-signature-policy",
            "every GTS v2 signature must verify under caller-pinned trust",
        ));
    }
    if graph.segment_authentication.is_empty()
        || graph
            .segment_authentication
            .iter()
            .any(|segment| segment.authenticity != Authenticity::Authenticated)
    {
        return Err(policy_error(
            memory,
            "gts-authenticated-segment-policy",
            "every readable GTS v2 segment must be fully authenticated",
        ));
    }
    if !matches!(
        graph.visibility,
        Visibility::Complete {
            unauthenticated_suppress: 0
        }
    ) {
        return Err(policy_error(
            memory,
            "gts-authenticated-visibility",
            "GTS v2 visibility must be complete and authenticated",
        ));
    }
    let observed_head: [u8; 32] = graph
        .segment_authentication
        .last()
        .map(|segment| segment.head)
        .ok_or_else(|| {
            policy_error(
                memory,
                "gts-authenticated-missing-head",
                "GTS v2 input has no checked segment head",
            )
        })?;
    if observed_head != policy.expected_head {
        return Err(policy_error(
            memory,
            "gts-authenticated-head-mismatch",
            "GTS v2 final head differs from the caller-pinned head",
        ));
    }
    let authenticated_segments = graph.segment_authentication.len();
    let loss_summary = v2_loss_summary(&graph);
    let fold = graph.into_complete_rdf().map_err(|cause| {
        policy_error_cause(
            memory,
            "gts-authenticated-incomplete",
            "GTS v2 input cannot publish a complete RDF fold",
            cause,
        )
    })?;
    let rows = fold.lines().count();
    if rows > policy.limits.first_generation.rows {
        return Err(policy_error_cause(
            memory,
            "gts-authenticated-read-limit",
            "GTS v2 RDF rows exceed the caller's row ceiling",
            GtsReadLimitError::rows(rows, policy.limits.first_generation),
        ));
    }
    let (dataset, projection_losses) = dataset_from_gts_v2_fold_with_losses(&fold)?;
    Ok(AuthenticatedGtsImportV1 {
        dataset,
        evidence: AuthenticatedGtsEvidenceV1 {
            generation: AuthenticatedGtsGenerationV1::Two,
            observed_head,
            signatures: signature_count,
            authenticated_segments,
            trusted_keys_supplied: policy.trusted_keys.len(),
        },
        losses: AuthenticatedGtsLossesV1 {
            envelope: RdfEnvelope::default().with_losses(projection_losses),
            second_generation: Some(loss_summary),
        },
    })
}

fn v2_loss_summary(graph: &RdfGraph<'_>) -> AuthenticatedGtsV2LossSummaryV1 {
    let annotation_multiplicities = graph
        .rdf
        .lines()
        .filter(|&line| {
            matches!(line, Line::Annotation(_, count, _) if count.get() > 1)
                && !graph.references.visible.hides_line(line)
        })
        .count();
    AuthenticatedGtsV2LossSummaryV1 {
        segments: graph.segment_authentication.len(),
        blobs: graph.blobs.len() + graph.external_blobs.len(),
        signatures: graph
            .signatures
            .iter()
            .map(|frame| frame.checks.len())
            .sum(),
        typed_values: graph.rdf.values().len(),
        bindings: graph.references.bindings.len(),
        suppressions: graph.references.suppressions.len(),
        annotation_multiplicities,
    }
}

fn invalid_key<S: Admission + ?Sized>(
    memory: &mut Memory<'_, S>,
    index: usize,
    detail: &str,
) -> RdfDiagnostic {
    policy_error_detail_display(
        memory,
        "gts-authenticated-invalid-key",
        "caller-pinned GTS public key is invalid",
        format_args!("key {index}: {detail}"),
    )
}

fn policy_error<S: Admission + ?Sized>(
    memory: &mut Memory<'_, S>,
    code: &'static str,
    message: impl fmt::Display,
) -> RdfDiagnostic {
    RdfDiagnostic::try_error_with_memory(code, &message, memory).unwrap_or_else(RdfDiagnostic::from)
}

fn policy_error_detail_display<S: Admission + ?Sized>(
    memory: &mut Memory<'_, S>,
    code: &'static str,
    message: impl fmt::Display,
    detail: impl fmt::Display,
) -> RdfDiagnostic {
    let result = (|| {
        let detail = memory.format(&detail)?;
        Ok::<_, purrdf_lex::allocation::StorageError>(
            RdfDiagnostic::try_error_with_memory(code, &message, memory)?.with_detail(detail),
        )
    })();
    result.unwrap_or_else(RdfDiagnostic::from)
}

fn policy_error_list<S, T>(
    memory: &mut Memory<'_, S>,
    code: &'static str,
    message: impl fmt::Display,
    values: &[T],
) -> RdfDiagnostic
where
    S: Admission + ?Sized,
    T: fmt::Display,
{
    let result = (|| {
        let mut detail = String::new();
        memory.append_text(&mut detail, |output| {
            for (index, value) in values.iter().enumerate() {
                if index != 0 {
                    let _ = output.write_str("; ");
                }
                let _ = write!(output, "{value}");
            }
        })?;
        Ok::<_, purrdf_lex::allocation::StorageError>(
            RdfDiagnostic::try_error_with_memory(code, &message, memory)?.with_detail(detail),
        )
    })();
    result.unwrap_or_else(RdfDiagnostic::from)
}

fn policy_error_cause<S: Admission + ?Sized>(
    memory: &mut Memory<'_, S>,
    code: &'static str,
    message: impl fmt::Display,
    cause: impl NativeError + 'static,
) -> RdfDiagnostic {
    let result = (|| {
        let detail = memory.format(&cause)?;
        let diagnostic =
            RdfDiagnostic::try_error_with_memory(code, &message, memory)?.with_detail(detail);
        diagnostic.with_native_cause(retain_native_cause(cause)?, memory)
    })();
    result.unwrap_or_else(RdfDiagnostic::from)
}

#[cfg(test)]
mod tests {
    use std::mem::size_of;

    use purrdf_core::canonical_labelling::Limit;
    use purrdf_ed25519::SigningKey;
    use purrdf_gts::cose::SigningKeyRef;
    use purrdf_gts::openpgp::{parse_secret_signing_key, parse_transport_key};
    use purrdf_gts::v2::{
        Line, RdfFold, ReadCapacity, ReadLabellingLimits, SegmentWriter, Term, read,
    };
    use purrdf_gts::writer::Writer;
    use purrdf_hash::error::ErrorValue;
    use purrdf_lex::allocation::Ceiling;
    use purrdf_lex::cbor::Value;
    use purrdf_testkit::error_capture::Capture;

    use super::*;

    const V1_KEY_ID: &str = "did:example:authenticated-import";

    fn policy(
        keys: Vec<AuthenticatedGtsKeyV1>,
        expected_head: [u8; 32],
    ) -> AuthenticatedGtsPolicyV1 {
        AuthenticatedGtsPolicyV1::new(
            keys,
            expected_head,
            AuthenticatedGtsSignaturePolicyV1::RequireAllTrusted,
            ReadLimits::default(),
        )
        .expect("the test policy is finite and has valid distinct keys")
    }

    fn v2_key(signer: &composite::SigningKey) -> AuthenticatedGtsKeyV1 {
        let (bytes, _) = v2_signed(&[SigningKeyRef::Composite(signer)]);
        let ReadGraph::Second(graph) = read(&bytes, ReadCapacity::default()).unwrap() else {
            panic!("the fixture is generation 2");
        };
        AuthenticatedGtsKeyV1::new(
            graph.signatures[0].checks[0].key_id.to_vec(),
            AuthenticatedGtsKeyAlgorithmV1::Composite,
            signer.verifying_key().to_bytes().to_vec(),
        )
    }

    fn clone_key(key: &AuthenticatedGtsKeyV1) -> AuthenticatedGtsKeyV1 {
        key.try_clone().expect("test key storage remains available")
    }

    #[test]
    fn authenticated_key_policy_and_v2_evidence_obey_one_admission_account() {
        let signer = composite::SigningKey::from_bytes(&[19; 64]).unwrap();
        let public_key = signer.verifying_key().to_bytes();
        let key_id = [3; 32];

        let refused_key = AuthenticatedGtsKeyV1::try_from_slices_with(
            &key_id,
            AuthenticatedGtsKeyAlgorithmV1::Composite,
            &public_key,
            &mut Memory::new(&mut Ceiling(0)),
        )
        .expect_err("an unadmitted key copy is refused");
        assert!(refused_key.storage_error().is_some());
        let exact_key = AuthenticatedGtsKeyV1::try_from_slices_with(
            &key_id,
            AuthenticatedGtsKeyAlgorithmV1::Composite,
            &public_key,
            &mut Memory::new(&mut Ceiling(key_id.len() + public_key.len())),
        )
        .expect("the exact key-copy storage remains valid");
        let mut reusable_account = Ceiling(1 + public_key.len());
        let mut reusable_memory = Memory::new(&mut reusable_account);
        AuthenticatedGtsKeyV1::try_from_slices_with(
            &key_id,
            AuthenticatedGtsKeyAlgorithmV1::Composite,
            &public_key,
            &mut reusable_memory,
        )
        .expect_err("the second span exceeds the reusable account");
        AuthenticatedGtsKeyV1::try_from_slices_with(
            &[3],
            AuthenticatedGtsKeyAlgorithmV1::Composite,
            &public_key,
            &mut reusable_memory,
        )
        .expect("a failed multi-span construction refunds both copies");

        let limits = ReadLimits::default();
        let refused_policy = AuthenticatedGtsPolicyV1::new_with_memory(
            vec![clone_key(&exact_key)],
            [0; 32],
            AuthenticatedGtsSignaturePolicyV1::RequireAllTrusted,
            limits,
            &mut Memory::new(&mut Ceiling(0)),
        )
        .expect_err("an unadmitted verification-key table is refused");
        assert!(refused_policy.storage_error().is_some());
        AuthenticatedGtsPolicyV1::new_with_memory(
            vec![exact_key],
            [0; 32],
            AuthenticatedGtsSignaturePolicyV1::RequireAllTrusted,
            limits,
            &mut Memory::new(&mut Ceiling(
                size_of::<VerificationKey>() + size_of::<composite::VerifyingKey>(),
            )),
        )
        .expect("the exact verification-key table storage remains valid");

        let (bytes, head) = v2_signed(&[SigningKeyRef::Composite(&signer)]);
        let policy = policy(vec![v2_key(&signer)], head);
        let refused_import = authenticated_import_gts_v1_with_memory(
            &bytes,
            &policy,
            &mut Memory::new(&mut Ceiling(0)),
        )
        .expect_err("unadmitted v2 key/evidence storage is refused");
        assert!(refused_import.storage_error().is_some());
        let exact_import_bytes = size_of::<[u8; 32]>() + size_of::<HeldKey<'_>>();
        let accepted = authenticated_import_gts_v1_with_memory(
            &bytes,
            &policy,
            &mut Memory::new(&mut Ceiling(exact_import_bytes)),
        )
        .expect("the exact v2 key/evidence storage remains valid");
        assert_eq!(accepted.evidence().observed_head(), head);
        let summary = accepted
            .losses()
            .second_generation()
            .expect("generation 2 retains its transport-loss summary");
        assert_eq!(summary.segments(), 1);
        assert_eq!(summary.blobs(), 1);
        assert_eq!(summary.signatures(), 1);
    }

    fn v2_signed(signers: &[SigningKeyRef<'_>]) -> (Vec<u8>, [u8; 32]) {
        let mut writer = SegmentWriter::new(Vec::new()).unwrap();
        writer.add_blob(b"authenticated RDF carrier", None).unwrap();
        let head = writer
            .add_signed_commit_with_mode(signers, purrdf_gts::v2::CompositeSigning::Deterministic)
            .unwrap();
        (writer.into_inner(), head)
    }

    fn v2_signed_rows(signer: &composite::SigningKey) -> (Vec<u8>, [u8; 32]) {
        let mut fold = RdfFold::default();
        let subject = fold
            .intern_term(Term::Iri("https://example.org/subject".into()))
            .unwrap();
        let predicate = fold
            .intern_term(Term::Iri("https://example.org/predicate".into()))
            .unwrap();
        for value in ["first", "second"] {
            let object = fold
                .intern_term(Term::Iri(format!("https://example.org/{value}").into()))
                .unwrap();
            fold.add_line(Line::Quad([subject, predicate, object], None))
                .unwrap();
        }
        let mut writer = SegmentWriter::new(Vec::new()).unwrap();
        writer.add_rdf(&fold).unwrap();
        let head = writer
            .add_signed_commit_with_mode(
                &[SigningKeyRef::Composite(signer)],
                purrdf_gts::v2::CompositeSigning::Deterministic,
            )
            .unwrap();
        (writer.into_inner(), head)
    }

    #[test]
    fn v2_applies_the_host_row_ceiling_before_dataset_publication() {
        let signer = composite::SigningKey::from_bytes(&[31; 64]).unwrap();
        let (bytes, head) = v2_signed_rows(&signer);
        let key = v2_key(&signer);

        let mut refused_limits = authenticated_gts_read_limits_v1(GtsReadLimits::DEFAULT);
        refused_limits.first_generation.rows = 1;
        let refused_policy = AuthenticatedGtsPolicyV1::new(
            vec![clone_key(&key)],
            head,
            AuthenticatedGtsSignaturePolicyV1::RequireAllTrusted,
            refused_limits,
        )
        .unwrap();
        let refused = authenticated_import_gts_v1(&bytes, &refused_policy)
            .expect_err("two generation 2 rows exceed a one-row host ceiling");
        assert_eq!(refused.code, "gts-authenticated-read-limit");
        let cause = Capture::read(
            refused
                .native_cause()
                .expect("the row refusal retains its typed read-limit cause"),
        );
        assert_eq!(cause.code, "gts-read-limit");
        assert!(matches!(cause.field("required"), ErrorValue::Unsigned(2)));
        assert!(matches!(cause.field("limit"), ErrorValue::Unsigned(1)));

        let mut accepted_limits = refused_limits;
        accepted_limits.first_generation.rows = 2;
        let accepted_policy = AuthenticatedGtsPolicyV1::new(
            vec![key],
            head,
            AuthenticatedGtsSignaturePolicyV1::RequireAllTrusted,
            accepted_limits,
        )
        .unwrap();
        let accepted = authenticated_import_gts_v1(&bytes, &accepted_policy)
            .expect("the adjacent exact two-row ceiling remains valid");
        assert_eq!(accepted.dataset().quad_count(), 2);
    }

    #[test]
    fn malformed_key_and_torn_v2_retain_their_native_causes() {
        let malformed = AuthenticatedGtsPolicyV1::new(
            vec![AuthenticatedGtsKeyV1::new(
                vec![1; 32],
                AuthenticatedGtsKeyAlgorithmV1::Ed25519,
                vec![0xff; 32],
            )],
            [0; 32],
            AuthenticatedGtsSignaturePolicyV1::RequireAllTrusted,
            ReadLimits::default(),
        )
        .expect_err("an invalid Ed25519 point is refused");
        let malformed_cause = Capture::read(
            malformed
                .native_cause()
                .expect("the malformed-key refusal retains its parser cause"),
        );
        assert_eq!(malformed_cause.code, "ed25519-invalid-public-key");

        let signer = composite::SigningKey::from_bytes(&[29; 64]).unwrap();
        let (mut bytes, head) = v2_signed(&[SigningKeyRef::Composite(&signer)]);
        bytes.pop();
        let torn = authenticated_import_gts_v1(&bytes, &policy(vec![v2_key(&signer)], head))
            .expect_err("a torn authenticated generation 2 tail is refused");
        let torn_cause = Capture::read(
            torn.native_cause()
                .expect("the torn-tail refusal retains its reader cause"),
        );
        assert_eq!(torn_cause.code, "gts-v2-read-error");
        let framing_tail = torn_cause.child("failure");
        assert_eq!(framing_tail.code, "gts-v2-read-framing-tail");
        assert_eq!(framing_tail.child("damage").code, "gts-v2-torn-tail");
    }

    #[test]
    fn v2_pins_rotation_and_refuses_mixed_or_missing_trust() {
        let first = composite::SigningKey::from_bytes(&[17; 64]).unwrap();
        let second = composite::SigningKey::from_bytes(&[29; 64]).unwrap();
        let (bytes, head) = v2_signed(&[
            SigningKeyRef::Composite(&first),
            SigningKeyRef::Composite(&second),
        ]);
        let keys = vec![v2_key(&first), v2_key(&second)];

        let accepted = authenticated_import_gts_v1(
            &bytes,
            &policy(keys.iter().map(clone_key).collect(), head),
        )
        .expect("adjacent pinned rotation is accepted");
        assert_eq!(accepted.evidence().signatures(), 2);
        assert_eq!(accepted.evidence().observed_head(), head);

        let unused_bad_id = AuthenticatedGtsKeyV1::new(
            vec![1],
            AuthenticatedGtsKeyAlgorithmV1::Composite,
            first.verifying_key().to_bytes().to_vec(),
        );
        let malformed_id = authenticated_import_gts_v1(
            &bytes,
            &policy(
                vec![clone_key(&keys[0]), clone_key(&keys[1]), unused_bad_id],
                head,
            ),
        )
        .expect_err("every supplied v2 key identifier is admitted even when unused");
        assert_eq!(malformed_id.code, "gts-authenticated-invalid-key");

        let mixed = authenticated_import_gts_v1(&bytes, &policy(vec![clone_key(&keys[0])], head))
            .expect_err("a valid signature from an untrusted co-signer is refused");
        assert_eq!(mixed.code, "gts-authenticated-signature-policy");

        let attacker = composite::SigningKey::from_bytes(&[41; 64]).unwrap();
        let attacker_key = v2_key(&attacker);
        let unpinned = authenticated_import_gts_v1(
            &bytes,
            &policy(vec![attacker_key, clone_key(&keys[1])], head),
        )
        .expect_err("signer-controlled key material cannot replace a pinned key");
        assert_eq!(unpinned.code, "gts-authenticated-signature-policy");

        let mut unsigned = SegmentWriter::new(Vec::new()).unwrap();
        unsigned.add_blob(b"unsigned", None).unwrap();
        unsigned.add_commit().unwrap();
        let unsigned = unsigned.into_inner();
        let missing = authenticated_import_gts_v1(&unsigned, &policy(keys, head))
            .expect_err("a missing signature is refused");
        assert_eq!(missing.code, "gts-authenticated-state");
    }

    #[test]
    fn v2_refuses_stale_and_torn_input_beside_valid_pinned_input() {
        let signer = composite::SigningKey::from_bytes(&[53; 64]).unwrap();
        let mut old_writer = SegmentWriter::new(Vec::new()).unwrap();
        old_writer
            .add_blob(b"older authenticated RDF carrier", None)
            .unwrap();
        let old_head = old_writer
            .add_signed_commit_with_mode(
                &[SigningKeyRef::Composite(&signer)],
                purrdf_gts::v2::CompositeSigning::Deterministic,
            )
            .unwrap();
        let old_bytes = old_writer.into_inner();
        let (bytes, head) = v2_signed(&[SigningKeyRef::Composite(&signer)]);
        assert_ne!(old_head, head);
        let keys = vec![v2_key(&signer)];
        authenticated_import_gts_v1(&bytes, &policy(keys.iter().map(clone_key).collect(), head))
            .expect("an intact artifact at the caller-pinned head is accepted");

        let mut exact_limits = ReadLimits::default();
        exact_limits.first_generation.encoded_input_bytes = bytes.len();
        let exact_policy = AuthenticatedGtsPolicyV1::new(
            vec![v2_key(&signer)],
            head,
            AuthenticatedGtsSignaturePolicyV1::RequireAllTrusted,
            exact_limits,
        )
        .expect("the exact complete-input ceiling is finite");
        authenticated_import_gts_v1(&bytes, &exact_policy)
            .expect("a generation 2 input exactly at the complete-byte ceiling is admitted");
        exact_limits.first_generation.encoded_input_bytes -= 1;
        let adjacent_policy = AuthenticatedGtsPolicyV1::new(
            vec![v2_key(&signer)],
            head,
            AuthenticatedGtsSignaturePolicyV1::RequireAllTrusted,
            exact_limits,
        )
        .expect("the adjacent complete-input ceiling remains finite");
        let adjacent = authenticated_import_gts_v1(&bytes, &adjacent_policy)
            .expect_err("one byte beyond the generation 2 complete-input ceiling is refused");
        assert_eq!(adjacent.code, "gts-authenticated-read-limit");
        let cause = Capture::read(
            adjacent
                .native_cause()
                .expect("the complete-input refusal retains its typed cause"),
        );
        assert_eq!(cause.code, "gts-read-limit");
        assert!(matches!(
            cause.field("required"),
            ErrorValue::Unsigned(required) if required == bytes.len() as u128
        ));
        assert!(matches!(
            cause.field("limit"),
            ErrorValue::Unsigned(limit) if limit == (bytes.len() - 1) as u128
        ));

        let stale = authenticated_import_gts_v1(
            &old_bytes,
            &policy(keys.iter().map(clone_key).collect(), head),
        )
        .expect_err("an older valid signed artifact is refused against the current pinned head");
        assert_eq!(stale.code, "gts-authenticated-head-mismatch");

        let torn = authenticated_import_gts_v1(&bytes[..bytes.len() - 1], &policy(keys, head))
            .expect_err("a torn authenticated commit is refused");
        assert!(matches!(
            torn.code.as_str(),
            "gts-authenticated-read" | "gts-authenticated-state" | "gts-authenticated-incomplete"
        ));

        let mut limits = ReadLimits::default();
        limits.second_generation.items = 1;
        let limited = AuthenticatedGtsPolicyV1::new(
            vec![v2_key(&signer)],
            head,
            AuthenticatedGtsSignaturePolicyV1::RequireAllTrusted,
            limits,
        )
        .unwrap();
        let refused = authenticated_import_gts_v1(&bytes, &limited)
            .expect_err("the finite item ceiling refuses before dataset publication");
        assert!(matches!(
            refused.code.as_str(),
            "gts-authenticated-read" | "gts-authenticated-state"
        ));
    }

    #[test]
    fn v2_validates_every_pin_binding_before_reading() {
        let signer = composite::SigningKey::from_bytes(&[59; 64]).unwrap();
        let unused = composite::SigningKey::from_bytes(&[61; 64]).unwrap();
        let (bytes, head) = v2_signed(&[SigningKeyRef::Composite(&signer)]);
        let signer_key = v2_key(&signer);
        let unused_key = v2_key(&unused);

        let accepted = authenticated_import_gts_v1(
            &bytes,
            &policy(vec![clone_key(&signer_key), clone_key(&unused_key)], head),
        )
        .expect("an unused pin remains admissible when its derived identifier is correct");
        assert_eq!(accepted.evidence().trusted_keys_supplied(), 2);

        let mut wrong_id = unused_key.key_id().to_vec();
        wrong_id[0] ^= 1;
        let wrong_unused = AuthenticatedGtsKeyV1::new(
            wrong_id,
            unused_key.algorithm(),
            unused_key.public_key().to_vec(),
        );
        let wrong_policy = policy(vec![clone_key(&signer_key), wrong_unused], head);
        let refused = authenticated_import_gts_v1(&bytes, &wrong_policy)
            .expect_err("every unused v2 pin must bind its identifier to its material");
        assert_eq!(refused.code, "gts-authenticated-invalid-key");

        let malformed = &bytes[..3];
        assert!(has_gts_v2_opener(malformed));
        let binding_first = authenticated_import_gts_v1(malformed, &wrong_policy)
            .expect_err("v2 pin binding is checked before malformed input reaches the reader");
        assert_eq!(binding_first.code, "gts-authenticated-invalid-key");
        let reader_error =
            authenticated_import_gts_v1(malformed, &policy(vec![signer_key, unused_key], head))
                .expect_err("correctly bound pins allow malformed input to reach the v2 reader");
        assert_eq!(reader_error.code, "gts-authenticated-read");
    }

    fn secret_armor() -> String {
        std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../vectors/openpgp/test_key.sec.asc"
        ))
        .unwrap()
    }

    fn public_armor() -> String {
        std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../vectors/openpgp/test_key.pub.asc"
        ))
        .unwrap()
    }

    fn v1_signed() -> (Vec<u8>, [u8; 32], [u8; 32]) {
        let public = public_armor();
        let raw_public = parse_transport_key(&public).unwrap().raw_public;
        let (signing_key, key_id) = parse_secret_signing_key(&secret_armor(), Some(V1_KEY_ID))
            .unwrap()
            .into_parts();
        let mut writer = Writer::new("purrdf.gts");
        writer.sign_with(signing_key, &key_id);
        writer.add_meta(Value::Map(vec![(
            Value::Text("gts:transportKey".to_owned()),
            Value::Map(vec![
                (Value::Text("kid".to_owned()), Value::Text(key_id)),
                (Value::Text("gpg".to_owned()), Value::Text(public)),
            ]),
        )]));
        writer.add_blob(b"v1 authenticated carrier", None, None);
        let bytes = writer.to_bytes();
        let head = writer.head().try_into().unwrap();
        (bytes, head, raw_public)
    }

    fn v1_segment(signer: SigningKey, key_id: &[u8], payload: &[u8]) -> (Vec<u8>, [u8; 32]) {
        let mut writer = Writer::new("purrdf.gts");
        writer.sign_ed25519_with(signer, key_id);
        writer.add_blob(payload, None, None);
        let head = writer.head().try_into().unwrap();
        (writer.into_bytes(), head)
    }

    fn v1_key(key_id: &[u8], signer: &SigningKey) -> AuthenticatedGtsKeyV1 {
        AuthenticatedGtsKeyV1::new(
            key_id.to_vec(),
            AuthenticatedGtsKeyAlgorithmV1::Ed25519,
            signer.verifying_key().to_bytes().to_vec(),
        )
    }

    #[test]
    fn v1_refuses_independent_segment_sequences_and_unsigned_tails() {
        let first = SigningKey::from_bytes(&[73; 32]);
        let second = SigningKey::from_bytes(&[79; 32]);
        let first_key = v1_key(b"first", &first);
        let second_key = v1_key(b"second", &second);
        let (mut rotated, _) = v1_segment(first, b"first", b"first signed segment");
        let (second_segment, rotated_head) =
            v1_segment(second, b"second", b"second signed segment");
        rotated.extend_from_slice(&second_segment);
        let refused_sequence = authenticated_import_gts_v1(
            &rotated,
            &policy(
                vec![clone_key(&first_key), clone_key(&second_key)],
                rotated_head,
            ),
        )
        .expect_err("an independent final segment head cannot pin earlier membership or order");
        assert_eq!(refused_sequence.code, "gts-authenticated-snapshot-policy");

        let (single, single_head) = v1_segment(
            SigningKey::from_bytes(&[73; 32]),
            b"first",
            b"one signed segment",
        );
        let single =
            authenticated_import_gts_v1(&single, &policy(vec![clone_key(&first_key)], single_head))
                .expect("one signed segment is fully bound by its pinned final head");
        assert_eq!(single.evidence().authenticated_segments(), 1);

        let mut detection_limits = ReadLimits::default();
        detection_limits.detection.encoded_opener_bytes = 0;
        let detection_policy = AuthenticatedGtsPolicyV1::new(
            vec![first_key, second_key],
            rotated_head,
            AuthenticatedGtsSignaturePolicyV1::RequireAllTrusted,
            detection_limits,
        )
        .unwrap();
        let detection_refused = authenticated_import_gts_v1(&rotated, &detection_policy)
            .expect_err("generation 1 must obey the shared opener-detection ceiling");
        assert_eq!(detection_refused.code, "gts-authenticated-read-limit");
        let detection_cause = Capture::read(
            detection_refused
                .native_cause()
                .expect("the detection refusal retains its native reader cause"),
        );
        assert_eq!(detection_cause.code, "gts-v2-read-error");
        assert_eq!(
            detection_cause.child("failure").code,
            "gts-read-detection-bytes"
        );

        let signer = SigningKey::from_bytes(&[83; 32]);
        let key = v1_key(b"tail", &signer);
        let (mut partially_signed, signed_head) = v1_segment(signer, b"tail", b"signed prefix");
        authenticated_import_gts_v1(
            &partially_signed,
            &policy(vec![clone_key(&key)], signed_head),
        )
        .expect("the adjacent artifact whose final frame is signed remains accepted");
        let mut unsigned_tail = Writer::appending(&partially_signed).unwrap();
        unsigned_tail.add_blob(b"unsigned tail", None, None);
        let tail_head = unsigned_tail.head().try_into().unwrap();
        partially_signed.extend_from_slice(&unsigned_tail.into_bytes());
        let refused = authenticated_import_gts_v1(&partially_signed, &policy(vec![key], tail_head))
            .expect_err(
                "a valid signature on a non-final frame cannot authenticate an unsigned tail",
            );
        assert_eq!(refused.code, "gts-authenticated-segment-policy");
    }

    #[test]
    fn policy_v1_rejects_duplicate_or_unadmitted_keys_and_every_unbounded_dimension() {
        let first = SigningKey::from_bytes(&[89; 32]);
        let second = SigningKey::from_bytes(&[97; 32]);
        let public_key = first.verifying_key().to_bytes();
        let empty_identifier = AuthenticatedGtsPolicyV1::new(
            vec![AuthenticatedGtsKeyV1::new(
                Vec::new(),
                AuthenticatedGtsKeyAlgorithmV1::Ed25519,
                public_key.to_vec(),
            )],
            [0; 32],
            AuthenticatedGtsSignaturePolicyV1::RequireAllTrusted,
            ReadLimits::default(),
        )
        .expect_err("an empty key identifier cannot select a caller pin");
        assert_eq!(empty_identifier.code, "gts-authenticated-invalid-key");
        AuthenticatedGtsPolicyV1::new(
            vec![AuthenticatedGtsKeyV1::new(
                b"arbitrary-v1-identifier".to_vec(),
                AuthenticatedGtsKeyAlgorithmV1::Ed25519,
                public_key.to_vec(),
            )],
            [0; 32],
            AuthenticatedGtsSignaturePolicyV1::RequireAllTrusted,
            ReadLimits::default(),
        )
        .expect("the same material remains valid under a nonempty arbitrary v1 identifier");
        let exact = v1_key(b"exact", &first);
        let exact_duplicate = AuthenticatedGtsPolicyV1::new(
            vec![clone_key(&exact), exact],
            [0; 32],
            AuthenticatedGtsSignaturePolicyV1::RequireAllTrusted,
            ReadLimits::default(),
        )
        .expect_err("an exact duplicate identifier and key is ambiguous");
        assert_eq!(exact_duplicate.code, "gts-authenticated-invalid-key");
        let duplicate = AuthenticatedGtsPolicyV1::new(
            vec![v1_key(b"same", &first), v1_key(b"same", &second)],
            [0; 32],
            AuthenticatedGtsSignaturePolicyV1::RequireAllTrusted,
            ReadLimits::default(),
        )
        .expect_err("a repeated identifier is ambiguous even when its material differs");
        assert_eq!(duplicate.code, "gts-authenticated-invalid-key");

        let hybrid = composite::SigningKey::from_bytes(&[42; 64]).unwrap();
        let malformed_unused = AuthenticatedGtsPolicyV1::new(
            vec![
                v2_key(&hybrid),
                AuthenticatedGtsKeyV1::new(
                    vec![101; 32],
                    AuthenticatedGtsKeyAlgorithmV1::Ed25519,
                    vec![1, 2, 3],
                ),
            ],
            [0; 32],
            AuthenticatedGtsSignaturePolicyV1::RequireAllTrusted,
            ReadLimits::default(),
        )
        .expect_err("unused malformed key material is refused at shared admission");
        assert_eq!(malformed_unused.code, "gts-authenticated-invalid-key");

        let valid_key = v2_key(&hybrid);
        let rejects = |set: fn(&mut ReadLimits)| {
            let mut limits = ReadLimits::default();
            set(&mut limits);
            let refused = AuthenticatedGtsPolicyV1::new(
                vec![clone_key(&valid_key)],
                [0; 32],
                AuthenticatedGtsSignaturePolicyV1::RequireAllTrusted,
                limits,
            )
            .expect_err("each maximum-valued dimension is unbounded");
            assert_eq!(refused.code, "gts-authenticated-unbounded-limits");
        };
        rejects(|limits| limits.detection.encoded_opener_bytes = usize::MAX);
        rejects(|limits| limits.detection.nesting_depth = usize::MAX);
        rejects(|limits| limits.detection.work = usize::MAX);
        rejects(|limits| limits.first_generation.encoded_input_bytes = usize::MAX);
        rejects(|limits| limits.first_generation.items = usize::MAX);
        rejects(|limits| limits.first_generation.encoded_frame_bytes = usize::MAX);
        rejects(|limits| limits.first_generation.decoded_frame_bytes = usize::MAX);
        rejects(|limits| limits.first_generation.decoded_blob_bytes = usize::MAX);
        rejects(|limits| limits.first_generation.total_decoded_bytes = usize::MAX);
        rejects(|limits| limits.first_generation.terms = usize::MAX);
        rejects(|limits| limits.first_generation.rows = usize::MAX);
        rejects(|limits| limits.first_generation.metadata_entries = usize::MAX);
        rejects(|limits| limits.first_generation.diagnostics = usize::MAX);
        rejects(|limits| limits.first_generation.work = usize::MAX);
        rejects(|limits| limits.second_generation.payload.stored_bytes_per_frame = u64::MAX);
        rejects(|limits| limits.second_generation.payload.decoded_bytes_per_frame = u64::MAX);
        rejects(|limits| limits.second_generation.payload.decoded_bytes_per_read = u64::MAX);
        rejects(|limits| limits.second_generation.formed_bytes = u64::MAX);
        rejects(|limits| limits.second_generation.rebuilt_bytes = u64::MAX);
        rejects(|limits| limits.second_generation.items = u64::MAX);
        rejects(|limits| limits.second_generation_nesting_depth = usize::MAX);
        rejects(|limits| {
            limits.labelling = Some(ReadLabellingLimits {
                lines_per_fold: u64::MAX,
                ..ReadLabellingLimits::default()
            });
        });
        rejects(|limits| limits.work.labelling_units = u64::MAX);
        rejects(|limits| limits.work.cryptographic_units = u64::MAX);
        rejects(|limits| {
            limits.labelling = Some(ReadLabellingLimits {
                bytes_per_read: u64::MAX,
                ..ReadLabellingLimits::default()
            });
        });
        // The walk limit stays at its maximum and the finite credit bounds the
        // work, so explicit default labelling limits are admitted.
        let mut named = ReadLimits::default();
        named.labelling = Some(ReadLabellingLimits {
            work: Limit::new(u64::MAX),
            ..ReadLabellingLimits::default()
        });
        AuthenticatedGtsPolicyV1::new(
            vec![clone_key(&valid_key)],
            [0; 32],
            AuthenticatedGtsSignaturePolicyV1::RequireAllTrusted,
            named,
        )
        .expect("default labelling limits under the finite credit are admitted");
        AuthenticatedGtsPolicyV1::new(
            vec![valid_key],
            [0; 32],
            AuthenticatedGtsSignaturePolicyV1::RequireAllTrusted,
            ReadLimits::default(),
        )
        .expect("the adjacent finite default policy remains admitted");
    }

    #[test]
    fn v1_ignores_attacker_embedded_key_and_accepts_adjacent_pin() {
        let (bytes, head, public) = v1_signed();
        let accepted = authenticated_import_gts_v1(
            &bytes,
            &policy(
                vec![AuthenticatedGtsKeyV1::new(
                    V1_KEY_ID.as_bytes().to_vec(),
                    AuthenticatedGtsKeyAlgorithmV1::Ed25519,
                    public,
                )],
                head,
            ),
        )
        .expect("the caller-pinned v1 signer and head are accepted");
        assert_eq!(
            accepted.evidence().generation(),
            AuthenticatedGtsGenerationV1::One
        );

        let attacker = SigningKey::from_bytes(&[67; 32]);
        let refused = authenticated_import_gts_v1(
            &bytes,
            &policy(
                vec![AuthenticatedGtsKeyV1::new(
                    V1_KEY_ID.as_bytes().to_vec(),
                    AuthenticatedGtsKeyAlgorithmV1::Ed25519,
                    attacker.verifying_key().to_bytes().to_vec(),
                )],
                head,
            ),
        )
        .expect_err("embedded key metadata cannot override the caller pin");
        assert_eq!(refused.code, "gts-authenticated-signature-policy");
    }
}
