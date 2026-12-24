// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The work budget of a forward read.
//!
//! A forward read runs no labelling, so it debits only the cryptographic
//! credit: the caller key-input schedule (tag 9) when the stream is created,
//! before it reads a byte, and then the key resolutions (tag 1), the openings
//! (tag 2) and the signature verifications (tag 5) of each frame, at the item
//! boundary at which the stream decides that frame and before it delivers any
//! event of it. The debits are the whole read's for the same frames, except
//! that a frame held and then healed is charged its signature verifications
//! once more, for its changed subject, so a forward read can spend more than a
//! whole read of one input. The debits of a forward read do not depend on the
//! chunks its bytes arrive in.

use core::num::NonZeroU64;

use crate::v2::read::{Credit, ReadStop, ReadWork, Spent};
use crate::v2::sealing::SealingInputs;
use crate::v2::signature::SignatureScope;
use crate::v2::{
    DIGEST_LENGTH, FrameEnvelope, FrameField, LinkCheck, PayloadBudget, ReadFailure,
    SignatureInputs,
};

type Digest = [u8; DIGEST_LENGTH];

/// The credits a forward read began with and what is left of its
/// cryptographic credit.
#[derive(Clone, Debug)]
pub(super) struct ForwardWork<'keys> {
    /// The credits before the key-input schedule, as the result states them.
    initial: ReadWork,
    /// The caller's private keys, whose lists the key-input schedule scans.
    sealing: Option<&'keys SealingInputs>,
    /// The remaining cryptographic credit and the caller's signal.
    cryptographic: Credit<'keys>,
    /// The stop of the key-input schedule, which ends the read before its
    /// first byte.
    key_inputs: Option<ReadStop>,
    /// The first pass over a recovered boundary admits only R11 operations.
    pub(super) openings_only: bool,
}

impl<'keys> ForwardWork<'keys> {
    /// Begin a read with `initial` and debit its key-input schedule.
    pub(super) fn begin(
        initial: ReadWork,
        signatures: &SignatureInputs<'keys>,
        sealing: Option<&'keys SealingInputs>,
    ) -> Self {
        let mut cryptographic = Credit::new(initial.cryptographic_units, signatures.stop());
        let key_inputs = cryptographic.debit_key_inputs(signatures, sealing).err();
        cryptographic.keep_ledger();
        Self {
            initial,
            sealing,
            cryptographic,
            key_inputs,
            openings_only: false,
        }
    }

    /// A new read with the same credits and inputs, for a stream that
    /// restarts: its key-input schedule is debited again.
    pub(super) fn restarted(&self, signatures: &SignatureInputs<'keys>) -> Self {
        Self::begin(self.initial, signatures, self.sealing)
    }

    /// The credits the read began with.
    pub(super) const fn initial(&self) -> ReadWork {
        self.initial
    }

    #[cfg(test)]
    pub(super) fn observed_debits(&self) -> &[crate::v2::read::ObservedDebit] {
        self.cryptographic.observed_debits()
    }

    /// The stop of the key-input schedule, as the failure a call of the
    /// stream returns before it reads or observes anything.
    ///
    /// # Errors
    /// [`ReadFailure::Stopped`] when the schedule stopped the read.
    pub(super) fn admitted(&self) -> Result<(), ReadFailure> {
        self.key_inputs
            .map_or(Ok(()), |stop| Err(ReadFailure::Stopped(stop)))
    }

    /// The live cryptographic credit, debited by the frames the stream
    /// decides.
    pub(super) const fn credit(&mut self) -> &mut Credit<'keys> {
        &mut self.cryptographic
    }

    /// A copy of the remaining credit for one observation. A projection of a
    /// declared end debits its own work from the copy, and the continuing
    /// stream keeps its remaining credit.
    pub(super) fn projection(&self) -> Credit<'keys> {
        self.cryptographic.clone()
    }

    /// Continue from what a copy of the credit spent: a recovery projection
    /// that the live read adopts, so its operations are charged to the live
    /// credit and are not charged again.
    ///
    /// # Errors
    /// An allocation refusal of the ledger.
    pub(super) fn resume(&mut self, spent: Spent) -> Result<(), ReadFailure> {
        self.cryptographic.absorb(spent)?;
        Ok(())
    }

    /// Charge the signature records of a held frame at the item boundary that
    /// holds it, for the subject its provisional link names, before the point
    /// or any item of it is delivered. The settled frame, and an observation
    /// of it, do not charge a record and subject again; a healed frame's
    /// changed subject is a new charge. A record that cannot be read is left
    /// to the decision of the frame.
    ///
    /// # Errors
    /// [`ReadFailure::Stopped`] at a failed debit or an observed signal. A
    /// refused allocation or another record failure is returned as the record
    /// checks report it; a wire-format failure is left to the decision of the frame.
    pub(super) fn charge_pending(
        &mut self,
        signatures: &SignatureInputs<'_>,
        envelope: &FrameEnvelope<'_>,
        link: LinkCheck,
        (at, registry, header): (u64, NonZeroU64, &Digest),
        payload: &PayloadBudget,
    ) -> Result<(), ReadFailure> {
        if self.openings_only {
            return Ok(());
        }
        let Some(identifier) = link.effective_identifier else {
            return Ok(());
        };
        let wire = envelope.check_wire_with_link(link, registry);
        if !(wire.signatures_valid
            && payload.admits_content(envelope.field_length(FrameField::Signatures)))
        {
            return Ok(());
        }
        let scope = SignatureScope {
            registry,
            header,
            identifier: &identifier,
            ordinary: 0,
            run_start: 0,
            link_holds: false,
            eligible: false,
        };
        self.cryptographic.locate(at);
        match signatures.check_records(
            envelope.read_field(FrameField::Signatures),
            &scope,
            Some(&mut self.cryptographic),
        ) {
            Ok(_) => Ok(()),
            // A record that breaks the wire grammar is the frame decision's
            // finding; every other failure, including a refused allocation or a
            // stopped credit, is the read's own.
            Err(ReadFailure::Wire(_)) => Ok(()),
            Err(failure) => Err(failure),
        }
    }
}
