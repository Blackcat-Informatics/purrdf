// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The work budget of a read: its two credits, the stage tags that name
//! a debit, and the `read_stopped` result of a read that ends at a failed
//! debit or at the caller's signal.
//!
//! A read holds one remaining value of each credit. The labelling credit
//! bounds the charges of the labelling debit schedule and the cryptographic
//! credit bounds the charges of the cryptographic schedule. A charge of one
//! class is debited only from the credit of its class, before the operation it
//! measures. The caller's signal is observed immediately before each debit and
//! at each stage boundary; a signal observed at the point of a failed debit is a
//! cancellation.

use core::fmt;
use std::collections::TryReserveError;
use std::sync::Arc;

use purrdf_core::StopSignal;
use purrdf_hash::error::ErrorValue;

use crate::FastMap;
use crate::v2::SignatureStatus;

use crate::v2::sealing::{SealingInputs, SegmentKey};
use crate::v2::{DIGEST_LENGTH, SignatureInputs};

/// The two credits of a read, each an unsigned 64-bit integer.
///
/// The default of each credit is `2^40` (1,099,511,627,776 units), a finite
/// ceiling chosen from the default read limits: the largest labelled weight a
/// read admits is `2^37` bytes over at most `2^26` lines per fold, so the
/// canonical-line-sequence charge of one such fold, `(1 + R(2^26))` times
/// `1 + ceil(size / 8)` summed over its lines, stays below `2^39`; the
/// cryptographic charges are bounded by `2^36` decoded bytes opened at one unit
/// per eight bytes, `2^26` items at 68 units a signature and the caller's key
/// lists. A nested read begins with the credit its outer read left.
///
/// A caller that wants no ceiling sets the field of the class, for example
/// `limits.work.labelling_units = u64::MAX`. A [`ReadLimits`](crate::v2::ReadLimits)
/// that does so is not finite, so [`ReadLimits::is_finite`](crate::v2::ReadLimits::is_finite)
/// is `false` and an authenticated import refuses it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ReadWork {
    /// The labelling credit `labelling_units`.
    pub labelling_units: u64,
    /// The cryptographic credit `cryptographic_units`.
    pub cryptographic_units: u64,
}

impl Default for ReadWork {
    fn default() -> Self {
        Self {
            labelling_units: 1 << 40,
            cryptographic_units: 1 << 40,
        }
    }
}

/// The credit that a failed debit names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum BudgetResource {
    /// The labelling credit (code 0).
    Labelling = 0,
    /// The cryptographic credit (code 1).
    Cryptographic = 1,
}

/// The stage tag of a debit. A tag is stable and carries no order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
#[non_exhaustive]
pub enum StageTag {
    /// The resolution of a key entry's segment key (cryptographic).
    SealedKeyResolution = 1,
    /// The decryption and commitment check of a sealed frame (cryptographic).
    SealedOpening = 2,
    /// The labelling run of a segment's own fold.
    OwnFoldLabelling = 3,
    /// The labelling run of the labelled set of the file.
    FoldLabelling = 4,
    /// The check of one signature (cryptographic).
    SignatureVerification = 5,
    /// The labelling run of the canonical check.
    CanonicalCheck = 6,
    /// Each labelling run of the converter outside compaction.
    ConverterLabelling = 7,
    /// The labelling run inside the converter's compaction.
    ConverterCompaction = 8,
    /// The canonicalization and validation of the caller's key inputs
    /// (cryptographic).
    KeyInputValidation = 9,
}

impl StageTag {
    /// The tag as the stage table assigns it.
    #[must_use]
    pub const fn code(self) -> u8 {
        self as u8
    }

    /// The credit that the stage debits.
    #[must_use]
    pub const fn resource(self) -> BudgetResource {
        match self {
            Self::SealedKeyResolution
            | Self::SealedOpening
            | Self::SignatureVerification
            | Self::KeyInputValidation => BudgetResource::Cryptographic,
            Self::OwnFoldLabelling
            | Self::FoldLabelling
            | Self::CanonicalCheck
            | Self::ConverterLabelling
            | Self::ConverterCompaction => BudgetResource::Labelling,
        }
    }
}

/// The result `read_stopped`: a failed debit or an observed signal. It carries
/// no labelling result, digest, map, guarantee, finding or partial outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ReadStopped {
    /// A credit could not cover a debit: the resource and the stage tag.
    Budget {
        /// The credit that failed.
        resource: BudgetResource,
        /// The stage of the failed debit.
        stage: StageTag,
    },
    /// The caller's signal was observed.
    Cancelled,
}

/// The nested file whose read was stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct StoppedChild {
    /// The blob name of the nested file.
    pub name: [u8; DIGEST_LENGTH],
    /// The depth at which it is read.
    pub depth: u8,
}

/// A read that ended before it gave a result.
///
/// `stopped` is the value the read returns. `stage` and `child` are the
/// diagnostic of the stop event, outside that value: `stage` is present for a
/// debit and for a tagged stage boundary and absent at an untagged boundary,
/// and `child` names the nested file whose read stopped, absent for a stop of
/// the outer read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ReadStop {
    /// The unchanged `read_stopped` value.
    pub stopped: ReadStopped,
    /// The stage at which the stop was observed.
    pub stage: Option<StageTag>,
    /// The nested file that was being read.
    pub child: Option<StoppedChild>,
}

impl ReadStop {
    /// A stop of the outer read at the failed debit of `stage`.
    #[must_use]
    pub const fn budget(stage: StageTag) -> Self {
        Self {
            stopped: ReadStopped::Budget {
                resource: stage.resource(),
                stage,
            },
            stage: Some(stage),
            child: None,
        }
    }

    /// A stop of the outer read at an observed signal.
    #[must_use]
    pub const fn cancelled(stage: Option<StageTag>) -> Self {
        Self {
            stopped: ReadStopped::Cancelled,
            stage,
            child: None,
        }
    }
}

impl fmt::Display for ReadStop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.stopped {
            ReadStopped::Budget { resource, stage } => write!(
                f,
                "the read ended at a failed {} debit in stage {}",
                match resource {
                    BudgetResource::Labelling => "labelling",
                    BudgetResource::Cryptographic => "cryptographic",
                },
                stage.code()
            ),
            ReadStopped::Cancelled => f.write_str("the read was cancelled by the caller"),
        }
    }
}

impl purrdf_hash::error::StructuredError for ReadStopped {
    purrdf_hash::error_visit! {
        Budget {resource,stage} => "gts-v2-read-budget" {
            "resource" => Unsigned(u128::from(*resource as u8)),
            "stage" => Unsigned(u128::from(stage.code())),
        },
        Cancelled => "gts-v2-read-cancelled" {},
    }
}

impl purrdf_hash::error::StructuredError for StoppedChild {
    purrdf_hash::error_visit! {
        @record self {name,depth} => "gts-v2-stopped-child" {
            "name" => Bytes(&self.name), "depth" => Unsigned(u128::from(self.depth)),
        }
    }
}

impl purrdf_hash::error::StructuredError for ReadStop {
    purrdf_hash::error_visit! {
        @record self { stopped, stage, child } => "gts-v2-read-stopped" {
            "stopped" => Cause(&self.stopped),
            "stage" => Value(self.stage.map_or(ErrorValue::Absent, |stage| ErrorValue::Unsigned(u128::from(stage.code())))),
            "child" => Value(self.child.as_ref().map_or(ErrorValue::Absent, |child| ErrorValue::Record(child))),
        }
    }
}

/// Observe the caller's signal at a stage boundary.
///
/// # Errors
/// [`ReadStop`] with the result `cancelled` when the signal is set.
pub(crate) fn observe(
    stop: Option<&dyn StopSignal>,
    stage: Option<StageTag>,
) -> Result<(), ReadStop> {
    if stop.is_some_and(StopSignal::stopped) {
        Err(ReadStop::cancelled(stage))
    } else {
        Ok(())
    }
}

/// One charged operation of a forward read, named by the source record it
/// works on and the cryptographic inputs it works with, so that the same
/// operation on the same record is charged once however often a prefix of the
/// stream is read again.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Operation {
    stage: u8,
    at: u64,
    context: [u8; DIGEST_LENGTH],
    subject: [u8; DIGEST_LENGTH],
    index: u64,
}

/// What a charged operation produced, kept so that the same operation is not
/// evaluated again.
#[derive(Clone, Debug)]
pub(crate) enum Outcome {
    /// Charged, with no outcome kept.
    Charged,
    /// The status of a signature verification, or none when the record
    /// was not verified.
    Signature(Option<SignatureStatus>),
    /// The segment key of a recipient wrap.
    Unwrapped(Option<SegmentKey>),
    /// The authenticated plaintext of a sealed opening.
    Opened(Arc<Plaintext>),
    /// The refusal of a sealed opening that failed authentication.
    Refused(Refusal),
}

/// The authenticated plaintext of a sealed frame, held while a pending loss
/// can still replay the frame. Its storage is admitted before it is kept, it
/// is wiped when it is dropped, and it does not print.
pub(crate) struct Plaintext(pub(in crate::v2) Vec<u8>);

impl Plaintext {
    pub(in crate::v2) fn wipe_owned(bytes: &mut std::borrow::Cow<'_, [u8]>) {
        if let std::borrow::Cow::Owned(bytes) = bytes {
            purrdf_hash::wipe_secret(bytes);
        }
    }

    /// Copy `bytes`.
    ///
    /// # Errors
    /// The allocation refusal of the copy.
    pub(crate) fn copy_of(bytes: &[u8]) -> Result<Self, TryReserveError> {
        crate::v2::fields::copy_bytes(bytes).map(Self)
    }

    /// The plaintext.
    pub(crate) fn as_slice(&self) -> &[u8] {
        &self.0
    }
}

impl Drop for Plaintext {
    fn drop(&mut self) {
        purrdf_hash::wipe_secret(self.0.as_mut_slice());
    }
}

impl fmt::Debug for Plaintext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Plaintext({} bytes)", self.0.len())
    }
}

/// Why a sealed opening failed authentication.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// The AEAD tag did not verify.
    Aead,
    /// The synthetic value disagrees.
    Commitment,
}

/// The operations a forward read has charged and the outcome of each
/// evaluation. The live credit writes through to the shared table; a copy
/// of the credit writes to its own overlay, which the live credit takes back
/// when it continues from the copy.
#[derive(Debug, Default)]
pub(crate) struct Ledger {
    shared: Arc<FastMap<Operation, Outcome>>,
    overlay: FastMap<Operation, Outcome>,
    direct: bool,
}

impl Clone for Ledger {
    fn clone(&self) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
            overlay: self.overlay.clone(),
            direct: false,
        }
    }
}

impl Ledger {
    fn get(&self, operation: &Operation) -> Option<&Outcome> {
        self.overlay
            .get(operation)
            .or_else(|| self.shared.get(operation))
    }

    fn put(&mut self, operation: Operation, outcome: Outcome) -> Result<(), TryReserveError> {
        let table = if self.direct {
            Arc::make_mut(&mut self.shared)
        } else {
            &mut self.overlay
        };
        table.try_reserve(1)?;
        table.insert(operation, outcome);
        Ok(())
    }
}

/// What a copy of a credit spent: its remaining value and the operations it
/// charged.
#[derive(Debug)]
pub(crate) struct Spent {
    remaining: u64,
    evaluations: u64,
    operations: Vec<(Operation, Outcome)>,
    #[cfg(test)]
    debits: Vec<ObservedDebit>,
}

#[cfg(test)]
#[derive(Clone, Copy, Debug)]
pub(in crate::v2) struct ObservedDebit {
    pub(in crate::v2) stage: StageTag,
    pub(in crate::v2) kind: &'static str,
    pub(in crate::v2) units: u64,
}

/// The remaining value of one credit during a read, and the caller's signal.
#[derive(Clone, Debug)]
pub(crate) struct Credit<'a> {
    pub(in crate::v2) verification: Option<&'a dyn crate::v2::signature::VerificationBudget>,
    remaining: u64,
    stop: Option<&'a dyn StopSignal>,
    ledger: Option<Ledger>,
    at: u64,
    evaluations: u64,
    #[cfg(test)]
    debits: Vec<ObservedDebit>,
}

impl<'a> Credit<'a> {
    pub(super) fn whole(remaining: u64, keys: &'a SignatureInputs<'a>) -> Self {
        Self {
            verification: keys.verification,
            ..Self::new(remaining, keys.stop())
        }
    }

    pub(crate) const fn new(remaining: u64, stop: Option<&'a dyn StopSignal>) -> Self {
        Self {
            verification: None,
            remaining,
            stop,
            ledger: None,
            at: 0,
            evaluations: 0,
            #[cfg(test)]
            debits: Vec::new(),
        }
    }

    /// Keep a ledger of the operations this credit charges: the live credit
    /// of a forward read, which writes through to it.
    pub(crate) fn keep_ledger(&mut self) {
        self.ledger = Some(Ledger {
            direct: true,
            ..Ledger::default()
        });
    }

    /// Drop every operation and outcome the live ledger holds: the read has no
    /// held frame and no pending loss, so no later boundary can reach one. A
    /// copy of the credit keeps its ledger: the live credit takes back what
    /// the copy charged, and the live read charges it again if the copy drops
    /// it.
    pub(crate) fn release_ledger(&mut self) {
        if let Some(ledger) = self.ledger.as_mut().filter(|ledger| ledger.direct) {
            if !ledger.shared.is_empty() {
                ledger.shared = Arc::default();
            }
            ledger.overlay = FastMap::default();
        }
    }

    /// The number of operations the ledger holds.
    #[cfg(test)]
    pub(crate) fn ledger_len(&self) -> usize {
        self.ledger
            .as_ref()
            .map_or(0, |ledger| ledger.shared.len() + ledger.overlay.len())
    }

    /// Name the source offset of the record the next operations work on.
    pub(crate) const fn locate(&mut self, at: u64) {
        self.at = at;
    }

    fn operation(
        &self,
        stage: StageTag,
        context: &[u8; DIGEST_LENGTH],
        subject: &[u8; DIGEST_LENGTH],
        index: u64,
    ) -> Operation {
        Operation {
            stage: stage as u8,
            at: self.at,
            context: *context,
            subject: *subject,
            index,
        }
    }

    /// Debit one operation unless the ledger shows it already charged at the
    /// located record with the same inputs.
    ///
    /// # Errors
    /// As [`Self::debit`], or an allocation refusal of the ledger.
    pub(crate) fn debit_operation(
        &mut self,
        (stage, context, subject, index): (
            StageTag,
            &[u8; DIGEST_LENGTH],
            &[u8; DIGEST_LENGTH],
            u64,
        ),
        units: u128,
    ) -> Result<(), crate::v2::ReadFailure> {
        let operation = self.operation(stage, context, subject, index);
        if self
            .ledger
            .as_ref()
            .is_some_and(|ledger| ledger.get(&operation).is_some())
        {
            return Ok(());
        }
        self.debit(units, stage)
            .map_err(crate::v2::ReadFailure::Stopped)?;
        if let Some(ledger) = &mut self.ledger {
            ledger.put(operation, Outcome::Charged)?;
        }
        Ok(())
    }

    /// The verification outcome the ledger holds for a record, when it was
    /// charged and checked already.
    pub(crate) fn verified(
        &self,
        context: &[u8; DIGEST_LENGTH],
        subject: &[u8; DIGEST_LENGTH],
        index: u64,
    ) -> Option<SignatureStatus> {
        let operation = self.operation(StageTag::SignatureVerification, context, subject, index);
        match self.ledger.as_ref()?.get(&operation)? {
            Outcome::Signature(status) => *status,
            _ => None,
        }
    }

    /// Keep the outcome of a verification charged at the located record.
    ///
    /// # Errors
    /// An allocation refusal of the ledger.
    pub(crate) fn keep_verified(
        &mut self,
        (context, subject, index): (&[u8; DIGEST_LENGTH], &[u8; DIGEST_LENGTH], u64),
        status: SignatureStatus,
    ) -> Result<(), TryReserveError> {
        let operation = self.operation(StageTag::SignatureVerification, context, subject, index);
        match &mut self.ledger {
            Some(ledger) => {
                self.evaluations += 1;
                ledger.put(operation, Outcome::Signature(Some(status)))
            }
            None => Ok(()),
        }
    }

    /// The number of cached evaluations (signature verifications, key
    /// unwraps and sealed openings) this read performed.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "the budget tests count evaluations")
    )]
    pub(crate) const fn evaluations(&self) -> u64 {
        self.evaluations
    }

    /// The outcome the ledger holds for the operation at the located record.
    fn outcome(
        &self,
        stage: StageTag,
        context: &[u8; DIGEST_LENGTH],
        subject: &[u8; DIGEST_LENGTH],
        index: u64,
    ) -> Option<&Outcome> {
        let operation = self.operation(stage, context, subject, index);
        self.ledger.as_ref()?.get(&operation)
    }

    /// Keep what an evaluation of an operation produced, for a copy of the
    /// credit: the live credit does not keep a plaintext or a key, because
    /// only a projection replays an operation. The evaluation is counted
    /// either way.
    fn keep_outcome(
        &mut self,
        (stage, context, subject, index): (
            StageTag,
            &[u8; DIGEST_LENGTH],
            &[u8; DIGEST_LENGTH],
            u64,
        ),
        outcome: Outcome,
    ) -> Result<(), TryReserveError> {
        self.evaluations += 1;
        let operation = self.operation(stage, context, subject, index);
        match &mut self.ledger {
            Some(ledger) if !ledger.direct => ledger.put(operation, outcome),
            _ => Ok(()),
        }
    }

    /// The outcome of the sealed opening charged at the located record, when
    /// a copy of the credit evaluated it already.
    pub(crate) fn opened(
        &self,
        context: &[u8; DIGEST_LENGTH],
        subject: &[u8; DIGEST_LENGTH],
        ordinal: u64,
    ) -> Option<&Outcome> {
        self.outcome(StageTag::SealedOpening, context, subject, ordinal)
            .filter(|outcome| matches!(outcome, Outcome::Opened(_) | Outcome::Refused(_)))
    }

    /// Keep the outcome of a sealed opening.
    ///
    /// # Errors
    /// An allocation refusal of the ledger.
    pub(crate) fn keep_opened(
        &mut self,
        (context, subject, ordinal): (&[u8; DIGEST_LENGTH], &[u8; DIGEST_LENGTH], u64),
        outcome: Outcome,
    ) -> Result<(), TryReserveError> {
        self.keep_outcome(
            (StageTag::SealedOpening, context, subject, ordinal),
            outcome,
        )
    }

    /// The key a recipient wrap produced at the located record, or `None`
    /// when no copy of the credit unwrapped it yet. The inner `None` is a wrap
    /// that did not open.
    pub(crate) fn unwrapped(
        &self,
        context: &[u8; DIGEST_LENGTH],
        subject: &[u8; DIGEST_LENGTH],
        entry: u64,
    ) -> Option<&Option<SegmentKey>> {
        match self.outcome(StageTag::SealedKeyResolution, context, subject, entry)? {
            Outcome::Unwrapped(key) => Some(key),
            _ => None,
        }
    }

    /// Keep the result of unwrapping a recipient wrap.
    ///
    /// # Errors
    /// An allocation refusal of the ledger.
    pub(crate) fn keep_unwrapped(
        &mut self,
        (context, subject, entry): (&[u8; DIGEST_LENGTH], &[u8; DIGEST_LENGTH], u64),
        key: Option<SegmentKey>,
    ) -> Result<(), TryReserveError> {
        self.keep_outcome(
            (StageTag::SealedKeyResolution, context, subject, entry),
            Outcome::Unwrapped(key),
        )
    }

    /// What this credit spent since the copy it was made from.
    pub(crate) fn spent(&self) -> Result<Spent, TryReserveError> {
        let mut operations = Vec::new();
        if let Some(ledger) = &self.ledger {
            operations.try_reserve_exact(ledger.overlay.len())?;
            operations.extend(ledger.overlay.iter().map(|(k, v)| (k.clone(), v.clone())));
        }
        Ok(Spent {
            remaining: self.remaining,
            evaluations: self.evaluations,
            operations,
            #[cfg(test)]
            debits: self.debits.clone(),
        })
    }

    /// Continue from what a copy of this credit spent: its remaining value
    /// and the operations it charged.
    ///
    /// # Errors
    /// An allocation refusal of the ledger.
    pub(crate) fn absorb(&mut self, spent: Spent) -> Result<(), TryReserveError> {
        self.remaining = spent.remaining;
        self.evaluations = spent.evaluations;
        #[cfg(test)]
        {
            self.debits = spent.debits;
        }
        if let Some(ledger) = &mut self.ledger {
            for (operation, outcome) in spent.operations {
                ledger.put(operation, outcome)?;
            }
        }
        Ok(())
    }

    /// Observe the caller's signal at a stage boundary of `stage`.
    ///
    /// # Errors
    /// `cancelled` at an observed signal.
    pub(crate) fn observe(&self, stage: StageTag) -> Result<(), ReadStop> {
        observe(self.stop, Some(stage))
    }

    pub(crate) const fn remaining(&self) -> u64 {
        self.remaining
    }

    #[cfg(test)]
    pub(in crate::v2) fn observed_debits(&self) -> &[ObservedDebit] {
        &self.debits
    }

    #[cfg(test)]
    pub(in crate::v2) fn name_last_debit(&mut self, kind: &'static str) {
        self.debits
            .last_mut()
            .expect("a nonzero charge succeeded")
            .kind = kind;
    }

    /// Debit `units` for `stage`: the signal is observed first, then the
    /// credit is checked, and a failed debit spends nothing.
    ///
    /// # Errors
    /// `cancelled` at an observed signal, `budget` for a charge above the
    /// remaining credit.
    pub(crate) fn debit(&mut self, units: u128, stage: StageTag) -> Result<(), ReadStop> {
        observe(self.stop, Some(stage))?;
        match u64::try_from(units) {
            Ok(units) if units <= self.remaining => {
                self.remaining -= units;
                #[cfg(test)]
                if units != 0 {
                    let kind = match stage {
                        StageTag::SignatureVerification => "signature",
                        StageTag::SealedKeyResolution => "unwrap",
                        StageTag::SealedOpening => "opening",
                        _ => "debit",
                    };
                    self.debits.push(ObservedDebit { stage, kind, units });
                }
                Ok(())
            }
            _ => Err(ReadStop::budget(stage)),
        }
    }

    /// Debit the scan and the ordering of one offered key list: for each
    /// entry in caller order `1 + ceil(k / 8)` for its logical size `k`, then
    /// `R(m)` times the sum of those charges for `m` entries.
    ///
    /// # Errors
    /// As [`Self::debit`], at the first failed debit.
    pub(crate) fn debit_list(&mut self, sizes: &[u64], stage: StageTag) -> Result<(), ReadStop> {
        let mut sum = 0u128;
        for &size in sizes {
            let units = 1 + u128::from(size).div_ceil(8);
            self.debit(units, stage)?;
            #[cfg(test)]
            self.name_last_debit("key_scan");
            sum += units;
        }
        let rounds = match sizes.len() {
            0 | 1 => 0,
            count => u128::from((count as u64 - 1).ilog2() + 1),
        };
        self.debit(rounds * sum, stage)?;
        #[cfg(test)]
        if rounds != 0 {
            self.name_last_debit("key_order");
        }
        Ok(())
    }

    /// Debit the caller key-input schedule: the stage boundary of tag 9, then
    /// the lists of the signature inputs and, when given, of the sealing
    /// inputs, in that order. Every access makes these debits before it reads
    /// a byte of the file.
    ///
    /// # Errors
    /// As [`Self::debit`], at the observed signal or the first failed debit.
    pub(crate) fn debit_key_inputs(
        &mut self,
        signatures: &SignatureInputs<'_>,
        sealing: Option<&SealingInputs>,
    ) -> Result<(), ReadStop> {
        self.observe(StageTag::KeyInputValidation)?;
        signatures.debit_key_inputs(self)?;
        if let Some(sealing) = sealing {
            sealing.debit_key_inputs(self)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: [u8; DIGEST_LENGTH] = [1; DIGEST_LENGTH];
    const ID: [u8; DIGEST_LENGTH] = [2; DIGEST_LENGTH];

    /// The amounts a copy of the live credit spent on a recovery segment stay
    /// spent and stay in the ledger when the copy is dropped after the live
    /// credit took them back, and the same operation is neither charged nor
    /// evaluated again by a later copy.
    #[test]
    fn a_discarded_copy_keeps_what_it_spent_in_the_live_credit_and_ledger() {
        let mut live = Credit::new(1000, None);
        live.keep_ledger();
        live.locate(40);
        {
            let mut copy = live.clone();
            copy.debit_operation((StageTag::SealedOpening, &KEY, &ID, 3), 100)
                .unwrap();
            copy.keep_opened(
                (&KEY, &ID, 3),
                Outcome::Opened(Arc::new(Plaintext::copy_of(b"plain").unwrap())),
            )
            .unwrap();
            live.absorb(copy.spent().unwrap()).unwrap();
        }
        assert_eq!(live.remaining(), 900, "the dropped copy's debit stays");
        assert_eq!(live.evaluations(), 1);
        assert!(
            live.opened(&KEY, &ID, 3).is_some(),
            "the ledger still holds the outcome"
        );
        let mut again = live.clone();
        again
            .debit_operation((StageTag::SealedOpening, &KEY, &ID, 3), 100)
            .unwrap();
        assert_eq!(again.remaining(), 900, "the operation is not charged again");
        assert!(matches!(
            again.opened(&KEY, &ID, 3),
            Some(Outcome::Opened(plain)) if plain.as_slice() == b"plain"
        ));
        let mut elsewhere = live.clone();
        elsewhere.locate(41);
        elsewhere
            .debit_operation((StageTag::SealedOpening, &KEY, &ID, 3), 100)
            .unwrap();
        assert_eq!(
            elsewhere.remaining(),
            800,
            "the same operation at another record is a different operation"
        );
    }

    /// A recovery projection that settles a pending frame and then has no
    /// frame held releases its own ledger. The operations it charged are still
    /// taken back by the live credit, so the live read that settles the same
    /// frame later does not charge them again, while the live ledger itself is
    /// released to keep its memory bounded.
    #[test]
    fn a_released_projection_hands_its_charges_to_the_live_credit() {
        let mut live = Credit::new(1000, None);
        live.keep_ledger();
        live.locate(40);
        let mut projection = live.clone();
        projection
            .debit_operation((StageTag::SealedOpening, &KEY, &ID, 3), 100)
            .unwrap();
        projection.release_ledger();
        live.absorb(projection.spent().unwrap()).unwrap();
        assert_eq!(live.remaining(), 900);
        live.debit_operation((StageTag::SealedOpening, &KEY, &ID, 3), 100)
            .unwrap();
        assert_eq!(
            live.remaining(),
            900,
            "the live read does not charge the projection's operation again"
        );
        live.release_ledger();
        assert_eq!(live.ledger_len(), 0, "the live ledger is released");
    }
}
