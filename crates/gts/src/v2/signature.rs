// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Signature inputs and verification under P6.

use core::num::NonZeroU64;
use purrdf_core::ownership::OwnedOrBorrowed;
use std::sync::OnceLock;

use purrdf_core::StopSignal;

use purrdf_hash::blake3::Hasher;
use purrdf_lex::cbor::head;

use crate::cose::composite;
use crate::mldsa65;

use super::fields::{Fields, push};
use super::read::{Credit, ReadStop, StageTag};
use super::{DIGEST_LENGTH, MalformedReason, REGISTRY_VERSION, ReadFailure, WireError};

type Digest = [u8; DIGEST_LENGTH];
pub(super) const COMPOSITE: u64 = 2;

/// The claimed identity, algorithm and public bytes of a caller-held key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeldKey<'a> {
    /// The key identifier that selects this entry.
    pub key_id: Digest,
    /// The registry code claimed for this public key.
    pub algorithm: u64,
    /// The encoded key, checked for consistency when selected.
    pub public_key: &'a [u8],
}

impl<'a> HeldKey<'a> {
    /// Identify the canonical P6 composite public key supplied by the caller.
    /// This computes the identifier only. Selection still validates the key
    /// and the caller separately grants trust for the intended scope.
    #[must_use]
    pub fn composite(public_key: &'a [u8; composite::PUBLIC_KEY_LENGTH]) -> Self {
        Self {
            key_id: key_identifier(COMPOSITE, public_key),
            algorithm: COMPOSITE,
            public_key,
        }
    }

    /// Whether this generation 2 identifier is derived from the claimed
    /// algorithm and public-key bytes.
    #[must_use]
    pub fn identifier_matches_material(&self) -> bool {
        self.algorithm == COMPOSITE
            && key_identifier(self.algorithm, self.public_key) == self.key_id
    }
}

/// Optional independent accounting for a whole read nested in a bounded
/// operation. The P7 credit and its verification ledger stay unchanged.
pub(super) trait VerificationBudget: Send + Sync + std::fmt::Debug {
    fn hash(&self, length: u64) -> Result<(), ReadStop>;
}

#[derive(Debug, Default)]
struct KeyLists<'a> {
    trusted: Vec<Digest>,
    held: Vec<HeldKey<'a>>,
    /// One consistency result per immutable canonical entry, shared across reads.
    consistent: Vec<OnceLock<bool>>,
    /// Deterministic encoding lengths in original caller order.
    offered_trusted: Vec<u64>,
    offered_held: Vec<u64>,
}

/// Caller-held keys and caller trust, in deterministic record order.
///
/// The inputs also record the logical size of every entry exactly as the
/// caller offered it, repetitions and caller order included, which the key
/// input schedule of the cryptographic credit charges, and the caller's
/// cancellation signal, which a read observes at each of its debits.
#[derive(Debug)]
pub struct SignatureInputs<'a> {
    lists: OwnedOrBorrowed<'a, KeyLists<'a>>,
    stop: Option<&'a dyn StopSignal>,
    pub(super) marks: Option<&'a super::MarkLimits>,
    pub(super) verification: Option<&'a dyn VerificationBudget>,
}

impl Default for SignatureInputs<'_> {
    fn default() -> Self {
        Self {
            lists: OwnedOrBorrowed::Owned(KeyLists::default()),
            stop: None,
            marks: None,
            verification: None,
        }
    }
}

/// The length of the deterministic CBOR head of `value`.
fn head_length(value: u64) -> u64 {
    head::head_len(value) as u64
}

/// Length of the encoded pair hashed to identify one public key.
fn identifier_length(key: &HeldKey<'_>) -> u64 {
    let length = key.public_key.len() as u64;
    1 + head_length(key.algorithm) + head_length(length) + length
}

/// The length of the deterministic encoding of `[key_id, algorithm, public_key]`.
fn held_entry_length(key: &HeldKey<'_>) -> u64 {
    let bytes = |length: u64| head_length(length) + length;
    1 + bytes(DIGEST_LENGTH as u64)
        + head_length(key.algorithm)
        + bytes(key.public_key.len() as u64)
}

pub(super) struct SignatureScope<'a> {
    pub(super) registry: NonZeroU64,
    pub(super) header: &'a Digest,
    pub(super) identifier: &'a Digest,
    pub(super) ordinary: u64,
    pub(super) run_start: u64,
    pub(super) link_holds: bool,
    pub(super) eligible: bool,
}

impl<'a> SignatureInputs<'a> {
    /// Sort the two sets by their encodings and remove exact duplicates.
    #[must_use]
    pub fn new(trusted: Vec<Digest>, held: Vec<HeldKey<'a>>) -> Self {
        let bytes = |length: u64| head_length(length) + length;
        let offered_trusted = trusted
            .iter()
            .map(|_| bytes(DIGEST_LENGTH as u64))
            .collect();
        let offered_held = held.iter().map(held_entry_length).collect();
        let cache = Vec::with_capacity(held.len());
        Self::from_offers(trusted, held, offered_trusted, offered_held, cache)
    }

    /// Record the offered key lengths, then sort and deduplicate the lookup tables.
    ///
    /// # Errors
    /// Returns the allocator's refusal to retain key lengths or consistency results.
    pub fn try_new(
        trusted: Vec<Digest>,
        held: Vec<HeldKey<'a>>,
    ) -> Result<Self, std::collections::TryReserveError> {
        let mut offered_trusted = Vec::new();
        offered_trusted.try_reserve_exact(trusted.len())?;
        offered_trusted.resize(
            trusted.len(),
            head_length(DIGEST_LENGTH as u64) + DIGEST_LENGTH as u64,
        );
        let mut offered_held = Vec::new();
        offered_held.try_reserve_exact(held.len())?;
        offered_held.extend(held.iter().map(held_entry_length));
        let mut cache = Vec::new();
        cache.try_reserve_exact(held.len())?;
        Ok(Self::from_offers(
            trusted,
            held,
            offered_trusted,
            offered_held,
            cache,
        ))
    }

    fn from_offers(
        mut trusted: Vec<Digest>,
        mut held: Vec<HeldKey<'a>>,
        offered_trusted: Vec<u64>,
        offered_held: Vec<u64>,
        mut consistent: Vec<OnceLock<bool>>,
    ) -> Self {
        trusted.sort_unstable();
        trusted.dedup();
        // Deterministic CBOR orders uint heads by value and byte strings by
        // length first within this fixed-shape record.
        held.sort_unstable_by_key(|key| {
            (
                key.key_id,
                key.algorithm,
                key.public_key.len(),
                key.public_key,
            )
        });
        held.dedup();
        consistent.resize_with(held.len(), OnceLock::new);
        Self {
            lists: OwnedOrBorrowed::Owned(KeyLists {
                trusted,
                held,
                consistent,
                offered_trusted,
                offered_held,
            }),
            stop: None,
            marks: None,
            verification: None,
        }
    }

    pub(super) fn metered<'b>(&'b self, budget: &'b dyn VerificationBudget) -> SignatureInputs<'b> {
        SignatureInputs {
            lists: OwnedOrBorrowed::Borrowed(&self.lists),
            stop: self.stop,
            marks: self.marks,
            verification: Some(budget),
        }
    }

    /// Honour hostile marks under these limits on a whole read and its nested reads.
    /// Sparse reads ignore marks. Set the limits on the stream for a forward read.
    #[must_use]
    pub const fn with_marks(mut self, limits: &'a super::MarkLimits) -> Self {
        self.marks = Some(limits);
        self
    }

    /// These inputs with the caller's cancellation signal, which a read
    /// observes immediately before each debit of its work budget and at each
    /// stage boundary.
    #[must_use]
    pub fn with_stop(mut self, stop: &'a dyn StopSignal) -> Self {
        self.stop = Some(stop);
        self
    }

    pub(super) const fn stop(&self) -> Option<&'a dyn StopSignal> {
        self.stop
    }

    /// The caller key-input schedule for the lists these inputs hold: for
    /// each list in turn, a scan debit of `1 + ceil(k / 8)` for each offered
    /// entry in caller order, then the ordering debit `R(m)` times the sum of
    /// the scan debits; after the ordering of the held keys, the identifier of
    /// each canonical held key of the performed algorithm.
    pub(super) fn debit_key_inputs(&self, credit: &mut Credit<'_>) -> Result<(), ReadStop> {
        let stage = StageTag::KeyInputValidation;
        for (list, offered) in [&self.lists.offered_trusted, &self.lists.offered_held]
            .into_iter()
            .enumerate()
        {
            credit.debit_list(offered, stage)?;
            if list == 1 {
                for (index, key) in self
                    .lists
                    .held
                    .iter()
                    .enumerate()
                    .filter(|(_, key)| key.algorithm == COMPOSITE)
                {
                    credit.debit(64 + (key.public_key.len() as u128).div_ceil(8), stage)?;
                    #[cfg(test)]
                    credit.name_last_debit("held_key_identifier");
                    if let Some(budget) = self.verification {
                        budget.hash(identifier_length(key))?;
                    }
                    self.lists.consistent[index].get_or_init(|| key.identifier_matches_material());
                }
            }
        }
        Ok(())
    }

    /// The caller's trusted key identifiers, in deterministic order.
    #[must_use]
    pub fn trusted_keys(&self) -> &[Digest] {
        &self.lists.trusted
    }

    /// The caller's held key records, in deterministic order.
    #[must_use]
    pub fn held_keys(&self) -> &[HeldKey<'a>] {
        &self.lists.held
    }

    pub(super) fn check_records(
        &self,
        mut fields: Fields<'_>,
        scope: &SignatureScope<'_>,
        mut credit: Option<&mut Credit<'_>>,
    ) -> Result<(Vec<SignatureCheck>, bool), ReadFailure> {
        // The stage boundary of the signature check of one record list.
        if let Some(credit) = credit.as_deref() {
            credit
                .observe(StageTag::SignatureVerification)
                .map_err(ReadFailure::Stopped)?;
        }
        let count = fields.array()?;
        let mut checks = Vec::new();
        let mut authenticates = false;
        for record in 0..count {
            let signature = SignatureRecord::read(&mut fields, scope.registry)?;
            let status = self.verify(
                &signature,
                scope.header,
                scope.identifier,
                record,
                credit.as_deref_mut(),
            )?;
            let covered = status == SignatureStatus::Valid && scope.link_holds;
            let authenticated = covered
                && scope.eligible
                && self.lists.trusted.binary_search(signature.key_id).is_ok();
            authenticates |= authenticated;
            push(
                &mut checks,
                SignatureCheck {
                    algorithm: signature.algorithm,
                    key_id: *signature.key_id,
                    status,
                    coverage_first: if covered {
                        scope.run_start
                    } else {
                        scope.ordinary
                    },
                    coverage_end: scope.ordinary + u64::from(covered),
                    authenticated,
                },
            )?;
        }
        Ok((checks, authenticates))
    }

    pub(super) fn verify(
        &self,
        signature: &SignatureRecord<'_>,
        header: &Digest,
        identifier: &Digest,
        record: u64,
        mut credit: Option<&mut Credit<'_>>,
    ) -> Result<SignatureStatus, ReadFailure> {
        let charge = |length| {
            self.verification.map_or(Ok(()), |budget| {
                budget.hash(length).map_err(ReadFailure::Stopped)
            })
        };
        Ok(
            match Self::select(&self.lists.held, signature, |index, key| {
                if credit.is_none() {
                    charge(identifier_length(key))?;
                }
                Ok::<_, ReadFailure>(
                    *self.lists.consistent[index].get_or_init(|| key.identifier_matches_material()),
                )
            })? {
                Selection::Settled(status) => status,
                Selection::Verify(key) => {
                    // A record already charged and checked at this source
                    // record for this subject keeps its outcome and is not
                    // charged or checked again.
                    let kept = credit
                        .as_deref()
                        .and_then(|credit| credit.verified(header, identifier, record));
                    if let Some(status) = kept {
                        status
                    } else {
                        // The debit of one verification follows the
                        // algorithm, key-held, key-consistent and length
                        // steps and precedes the verification itself:
                        // `64 + ceil(32 / 8)`.
                        if let Some(credit) = credit.as_deref_mut() {
                            credit
                                .debit(
                                    64 + (DIGEST_LENGTH as u128).div_ceil(8),
                                    StageTag::SignatureVerification,
                                )
                                .map_err(ReadFailure::Stopped)?;
                        }
                        let status = Self::verify_key(
                            key,
                            signature,
                            header,
                            identifier,
                            charge,
                            ReadFailure::Signature,
                        )?;
                        if let Some(credit) = credit {
                            credit.keep_verified((header, identifier, record), status)?;
                        }
                        status
                    }
                }
            },
        )
    }

    pub(super) fn verify_held(
        held: &[HeldKey<'a>],
        record: &SignatureRecord<'_>,
        header: &Digest,
        frame: &Digest,
    ) -> Result<SignatureStatus, mldsa65::Error> {
        match Self::select(held, record, |_, key| {
            Ok::<_, mldsa65::Error>(key.identifier_matches_material())
        })? {
            Selection::Settled(status) => Ok(status),
            Selection::Verify(key) => Self::verify_key(
                key,
                record,
                header,
                frame,
                |_| Ok(()),
                std::convert::identity,
            ),
        }
    }

    /// The steps before a verification: the algorithm, the key held, the key
    /// consistent with its identifier, and the lengths.
    fn select<'k, E>(
        held: &'k [HeldKey<'a>],
        record: &SignatureRecord<'_>,
        mut consistent: impl FnMut(usize, &HeldKey<'_>) -> Result<bool, E>,
    ) -> Result<Selection<'k, 'a>, E> {
        use SignatureStatus as Status;

        if record.algorithm != COMPOSITE {
            return Ok(Selection::Settled(Status::Unverified(
                SignatureUnverified::UnknownAlgorithm,
            )));
        }
        let first = held.partition_point(|key| key.key_id < *record.key_id);
        let mut named = held[first..]
            .iter()
            .take_while(|key| key.key_id == *record.key_id)
            .peekable();
        if named.peek().is_none() {
            return Ok(Selection::Settled(Status::Unverified(
                SignatureUnverified::KeyNotHeld,
            )));
        }
        for (offset, key) in named.enumerate() {
            if key.algorithm == record.algorithm && consistent(first + offset, key)? {
                if key.public_key.len() != composite::PUBLIC_KEY_LENGTH
                    || record.value.len() != composite::SIGNATURE_LENGTH
                {
                    return Ok(Selection::Settled(Status::Invalid(
                        SignatureInvalid::ValueLength,
                    )));
                }
                return Ok(Selection::Verify(key));
            }
        }
        Ok(Selection::Settled(Status::Invalid(
            SignatureInvalid::KeyMismatch,
        )))
    }

    fn verify_key<E>(
        key: &HeldKey<'_>,
        record: &SignatureRecord<'_>,
        header: &Digest,
        frame: &Digest,
        mut charge: impl FnMut(u64) -> Result<(), E>,
        operation: fn(mldsa65::Error) -> E,
    ) -> Result<SignatureStatus, E> {
        use SignatureStatus as Status;

        charge(1 + head_length(record.algorithm) + 3 * 34)?;
        let message = signature_message(record.algorithm, record.key_id, header, frame);
        Ok(
            match composite::verify_components(key.public_key, &message, record.value, |length| {
                charge(length as u64)
            }) {
                Err(composite::ComponentVerificationError::Budget(cause)) => return Err(cause),
                Ok(()) => Status::Valid,
                Err(composite::ComponentVerificationError::Length) => {
                    Status::Invalid(SignatureInvalid::ValueLength)
                }
                Err(composite::ComponentVerificationError::Classical) => {
                    Status::Invalid(SignatureInvalid::CompositeClassical)
                }
                Err(composite::ComponentVerificationError::PostQuantum) => {
                    Status::Invalid(SignatureInvalid::CompositePostQuantum)
                }
                Err(composite::ComponentVerificationError::Operation(cause)) => {
                    return Err(operation(cause));
                }
            },
        )
    }
}

/// What the steps before a verification decide.
enum Selection<'k, 'a> {
    /// The status is settled and no verification is made.
    Settled(SignatureStatus),
    /// The signature is verified under this held key.
    Verify(&'k HeldKey<'a>),
}

/// Why a signature could not be verified.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SignatureUnverified {
    /// The algorithm is outside the reader's registry.
    UnknownAlgorithm,
    /// There was no held key with the signature's identifier.
    KeyNotHeld,
}

/// Why a signature check failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SignatureInvalid {
    /// No held key with the identifier matched its claimed identity.
    KeyMismatch,
    /// The key or signature had the wrong encoded length.
    ValueLength,
    /// A standalone Ed25519 verification diagnostic from the earlier draft.
    Ed25519(purrdf_ed25519::EncodedVerificationError),
    /// The classical component of the composite did not verify.
    CompositeClassical,
    /// The post-quantum component of the composite did not verify.
    CompositePostQuantum,
}

/// The verification outcome independently of trust and frame linkage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SignatureStatus {
    /// All checks of the algorithm passed.
    Valid,
    /// The first failed check.
    Invalid(SignatureInvalid),
    /// A required algorithm or key was unavailable.
    Unverified(SignatureUnverified),
}

impl thin_rust_error::StructuredError for SignatureStatus {
    thin_rust_error::error_visit! {
        Valid => "gts-v2-signature-valid" {},
        Invalid(reason) => "gts-v2-signature-invalid" { "reason" => Record(reason) },
        Unverified(reason) => "gts-v2-signature-unverified" { "reason" => Record(reason) },
    }
}

impl thin_rust_error::StructuredError for SignatureInvalid {
    thin_rust_error::error_visit! {
        KeyMismatch => "gts-v2-signature-key-mismatch" {},
        ValueLength => "gts-v2-signature-value-length" {},
        Ed25519(cause) => "gts-v2-signature-ed25519" { "cause" => Cause(cause) },
        CompositeClassical => "gts-v2-signature-composite-classical" {},
        CompositePostQuantum => "gts-v2-signature-composite-post-quantum" {},
    }
}

impl thin_rust_error::StructuredError for SignatureUnverified {
    thin_rust_error::error_visit! {
        UnknownAlgorithm => "gts-v2-signature-unknown-algorithm" {},
        KeyNotHeld => "gts-v2-signature-key-not-held" {},
    }
}

/// The verification, coverage and authentication of one frame signature.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SignatureCheck {
    /// The algorithm code from the record.
    pub algorithm: u64,
    /// The key identifier from the record.
    pub key_id: Digest,
    /// The independent status of the signature.
    pub status: SignatureStatus,
    /// Beginning of coverage in ordinary frame positions.
    pub coverage_first: u64,
    /// Exclusive end of coverage in ordinary frame positions.
    pub coverage_end: u64,
    /// Whether the signature authenticates under the caller's trust.
    pub authenticated: bool,
}

/// Authenticity of the counted ordinary frames in a segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Authenticity {
    /// At least one frame was counted, and all counted frames authenticate.
    Authenticated,
    /// Some counted frames authenticate.
    PartlyAuthenticated,
    /// No counted frame authenticates.
    Unauthenticated,
}

/// The signature-based authentication summary of one readable segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SegmentAuthentication {
    /// The file-relative segment ordinal.
    pub segment: u64,
    /// Authenticated ordinary frames, excluding indexes.
    pub authenticated_frames: u64,
    /// Authenticity across the counted frames.
    pub authenticity: Authenticity,
    /// Checked head after the segment's final retained ordinary frame.
    pub head: [u8; DIGEST_LENGTH],
}

#[derive(Clone, Debug, Default)]
struct CoverageCount {
    linked: u64,
    authenticated: u64,
    run_linked: u64,
    run_authenticated: u64,
}

impl CoverageCount {
    const fn begin_run(&mut self) {
        self.run_linked = 0;
        self.run_authenticated = 0;
    }

    const fn count_linked(&mut self) {
        self.linked += 1;
        self.run_linked += 1;
    }

    const fn authenticate(&mut self, commit: bool) {
        if commit {
            // A valid commit covers every linked frame in the prefix.
            self.authenticated = self.linked;
        } else {
            self.authenticated += self.run_linked - self.run_authenticated;
        }
        self.run_authenticated = self.run_linked;
    }
}

/// The counts of a frame whose signature records are checked, applied by
/// [`AuthenticationProgress::count`].
#[derive(Clone, Copy, Debug)]
pub(super) struct Counted {
    identifier: Digest,
    link_holds: bool,
    index: bool,
    /// Whether the verification trusted a key, and whether the frame is an
    /// eligible commit.
    trusted: Option<bool>,
}

impl Counted {
    /// Whether a trusted key verified a record of the frame.
    pub(super) const fn trusted(&self) -> bool {
        self.trusted.is_some()
    }
}

#[derive(Clone, Debug)]
pub(super) struct AuthenticationProgress {
    /// Last counted non-index head; the live verifier can advance through a closing index.
    head: Digest,
    pub(super) run_start: u64,
    counted: u64,
    ordinary: CoverageCount,
    suppression: CoverageCount,
}

impl AuthenticationProgress {
    pub(super) fn new(head: Digest) -> Self {
        Self {
            head,
            run_start: 0,
            counted: 0,
            ordinary: CoverageCount::default(),
            suppression: CoverageCount::default(),
        }
    }

    /// Count the frame in its run and check its signature records, debiting
    /// each verification from `credit` before it runs.
    ///
    /// # Errors
    /// A malformed record, a verifier failure, a host storage refusal, or the
    /// stop of a failed debit or an observed signal.
    pub(super) fn record_frame(
        &mut self,
        inputs: &SignatureInputs<'_>,
        fields: Option<Fields<'_>>,
        scope: SignatureScope<'_>,
        kind: Option<super::FrameType>,
        credit: &mut Credit<'_>,
    ) -> Result<(Vec<SignatureCheck>, bool), ReadFailure> {
        let (checks, counted) = self.check_frame(inputs, fields, scope, kind, credit)?;
        let trusted = counted.trusted();
        self.count(counted);
        Ok((checks, trusted))
    }

    /// Check the signature records of a frame, debiting each verification
    /// from `credit` before it runs, and place the frame in its run. The
    /// counts of the frame wait for [`Self::count`], which the caller applies
    /// in the frame's turn.
    ///
    /// # Errors
    /// A malformed record, a verifier failure, a host storage refusal, or the
    /// stop of a failed debit or an observed signal.
    pub(super) fn check_frame(
        &mut self,
        inputs: &SignatureInputs<'_>,
        fields: Option<Fields<'_>>,
        mut scope: SignatureScope<'_>,
        kind: Option<super::FrameType>,
        credit: &mut Credit<'_>,
    ) -> Result<(Vec<SignatureCheck>, Counted), ReadFailure> {
        if !scope.link_holds {
            self.run_start = scope.ordinary + 1;
        }
        let mut counted = Counted {
            identifier: *scope.identifier,
            link_holds: scope.link_holds,
            index: kind.is_some_and(super::FrameType::is_closing_index),
            trusted: None,
        };
        let commit = kind == Some(super::FrameType::Commit) && scope.eligible;
        let Some(fields) = fields else {
            return Ok((Vec::new(), counted));
        };
        scope.run_start = self.run_start;
        let (checks, trusted) = inputs.check_records(fields, &scope, Some(credit))?;
        counted.trusted = trusted.then_some(commit);
        Ok((checks, counted))
    }

    /// Count a checked frame in its run: the counts of a frame apply after
    /// every earlier frame has folded.
    pub(super) const fn count(&mut self, counted: Counted) {
        if !counted.link_holds {
            self.ordinary.begin_run();
            self.suppression.begin_run();
        }
        if !counted.index {
            self.count_frame(counted.identifier, counted.link_holds);
        }
        if let Some(commit) = counted.trusted {
            self.authenticate(commit);
        }
    }

    pub(super) const fn begin_run(&mut self, first: u64) {
        self.run_start = first;
        self.ordinary.begin_run();
        self.suppression.begin_run();
    }

    pub(super) const fn count_frame(&mut self, head: Digest, link_holds: bool) {
        // Every counted frame already fits the range's ordinary count.
        self.head = head;
        self.counted += 1;
        if link_holds {
            self.ordinary.count_linked();
        }
    }

    pub(super) const fn count_folded_suppression(&mut self, authenticates: bool) {
        self.suppression.count_linked();
        if authenticates {
            self.suppression.authenticate(false);
        }
    }

    pub(super) const fn authenticate(&mut self, commit: bool) {
        self.ordinary.authenticate(commit);
        self.suppression.authenticate(commit);
    }

    pub(super) const fn folded_suppressions(&self) -> u64 {
        self.suppression.linked
    }

    pub(super) const fn unauthenticated_suppressions(&self) -> u64 {
        self.suppression.linked - self.suppression.authenticated
    }

    pub(super) const fn summary(&self, segment: u64) -> SegmentAuthentication {
        let authenticated_frames = self.authenticated_frames();
        let authenticity = Authenticity::from_counts(authenticated_frames, self.counted);
        SegmentAuthentication {
            segment,
            authenticated_frames,
            authenticity,
            head: self.head,
        }
    }

    pub(super) const fn authenticated_frames(&self) -> u64 {
        self.ordinary.authenticated
    }
}

impl Authenticity {
    pub(super) const fn from_counts(authenticated: u64, counted: u64) -> Self {
        if authenticated == 0 {
            Self::Unauthenticated
        } else if authenticated == counted {
            Self::Authenticated
        } else {
            Self::PartlyAuthenticated
        }
    }
}

pub(super) struct SignatureRecord<'a> {
    pub(super) algorithm: u64,
    pub(super) key_id: &'a Digest,
    pub(super) value: &'a [u8],
}

impl<'a> SignatureRecord<'a> {
    pub(super) fn read(fields: &mut Fields<'a>, registry: NonZeroU64) -> Result<Self, WireError> {
        Self::read_as(fields, registry, REGISTRY_VERSION)
    }

    /// Read a record as a reader of version `reader` judges it in a segment
    /// of `registry`.
    pub(super) fn read_as(
        fields: &mut Fields<'a>,
        registry: NonZeroU64,
        reader: u64,
    ) -> Result<Self, WireError> {
        fields.record(3)?;
        let offset = fields.offset();
        let algorithm = signature_algorithm_as(fields.uint()?, registry, offset, reader)?;
        Ok(Self {
            algorithm,
            key_id: fields.fixed_bytes()?,
            value: fields.bytes()?,
        })
    }
}

pub(super) fn signature_algorithm(
    algorithm: u64,
    registry: NonZeroU64,
    offset: usize,
) -> Result<u64, WireError> {
    signature_algorithm_as(algorithm, registry, offset, REGISTRY_VERSION)
}

/// The algorithm judged by a reader of version `reader` in a segment of
/// `registry`: below the composite it is never registered, and above it only
/// a segment above the reader leaves it to the table of 3.3.
pub(super) fn signature_algorithm_as(
    algorithm: u64,
    registry: NonZeroU64,
    offset: usize,
    reader: u64,
) -> Result<u64, WireError> {
    if algorithm < COMPOSITE || (algorithm > COMPOSITE && registry.get() <= reader) {
        return Err(WireError::new(MalformedReason::UnregisteredValue, offset));
    }
    Ok(algorithm)
}

pub(super) fn key_identifier(algorithm: u64, public_key: &[u8]) -> Digest {
    let mut hash = Hasher::new_derive_key("gts2 key id");
    hash.update(&[0x82]);
    hash_head(&mut hash, head::UNSIGNED, algorithm);
    hash_bytes(&mut hash, public_key);
    *hash.finalize().as_bytes()
}

pub(super) fn signature_message(
    algorithm: u64,
    key_id: &Digest,
    header: &Digest,
    frame: &Digest,
) -> Digest {
    let mut hash = Hasher::new_derive_key("gts2 signature subject");
    hash.update(&[0x84]);
    hash_head(&mut hash, head::UNSIGNED, algorithm);
    for digest in [key_id, header, frame] {
        hash_bytes(&mut hash, digest);
    }
    *hash.finalize().as_bytes()
}

pub(super) fn hash_bytes(hash: &mut Hasher, bytes: &[u8]) {
    head::with_encoded_bytes(bytes, |head, body| {
        hash.update(head);
        hash.update(body);
    });
}

pub(super) fn hash_head(hash: &mut Hasher, major: u8, value: u64) {
    head::with_encoded_head(major, value, |encoded| hash.update(encoded));
}

#[cfg(test)]
mod tests {
    use super::{HeldKey, key_identifier};

    #[test]
    fn held_key_binding_requires_a_registered_algorithm_and_its_derived_id() {
        let public_key = &[11; crate::cose::composite::PUBLIC_KEY_LENGTH];
        let mut key = HeldKey::composite(public_key);
        assert!(key.identifier_matches_material());
        key.key_id[0] ^= 1;
        assert!(!key.identifier_matches_material());
        key.algorithm = 1;
        key.key_id = key_identifier(1, public_key);
        assert!(!key.identifier_matches_material());
    }
}
