// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P12 §6 external delivery. A shared durable reservation protects the
//! attempt even if the host loses its response or crashes before settlement.

use super::{Digest, Error, Head, Record, Results};

/// Identity shared by all hosts consuming the same committed intent.
/// Knowledge of this key confers no authority.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct EffectKey {
    /// Immutable release.
    pub release: Digest,
    /// Original invocation identifier.
    pub invocation: Digest,
    /// Zero-based position in the ordered intent list.
    pub ordinal: u64,
}
purrdf_hash::debug_non_exhaustive!(EffectKey {});

/// Evidence for a separate external grant. Keep the record and payload
/// inside the authorized host boundary.
#[non_exhaustive]
pub struct Effect<'a> {
    /// Stable deduplication key.
    pub key: EffectKey,
    /// Locally verified decision and original request identity.
    pub head: &'a Head,
    /// Prior image, program, policy, actor and audience.
    pub record: &'a Record,
    /// Declared and granted label.
    pub label: &'a str,
    /// Exact committed intent bytes.
    pub bytes: &'a [u8],
}
purrdf_hash::debug_non_exhaustive!(['a] Effect<'a> {});

/// Definitive external evidence, independent of state publication.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolution {
    /// The destination confirms the effect.
    Delivered,
    /// The destination definitively refused the effect.
    Rejected,
}

/// Result of an atomic check and reservation in the host ledger.
pub enum Reservation<SendOnce> {
    /// One attempt bound to this host and its new durable claim.
    Fresh(SendOnce),
    /// An earlier attempt may have sent the effect.
    Pending,
    /// A durable decision already exists.
    Settled(Resolution),
}
purrdf_hash::debug_non_exhaustive!([SendOnce] Reservation<SendOnce> {});

/// External delivery status. An uncertain attempt requires reconciliation
/// even when the local publication and its receipt are both verified.
#[derive(Debug)]
#[must_use]
pub enum Delivery {
    /// Durable disposition for this effect.
    Settled(Resolution),
    /// No definitive, durable disposition is available. Never resend.
    Uncertain {
        /// Key for an independent lookup after the execution data is gone.
        key: EffectKey,
        /// Failure to establish or record the disposition.
        cause: Error,
    },
}

/// Authorized consumer of committed intents. All writers for one release
/// must use the same durable ledger and retain pending claims across crashes.
pub trait EffectHost {
    /// Check external authority and witness agreement for this exact
    /// decision, principal, audience, policy, label and payload. Atomically
    /// reserve the key as pending before returning `Fresh`. Keep the grant
    /// valid through the attempt. Bind the returned sender to this host,
    /// claim and effect. Never reclaim an existing key.
    ///
    /// # Errors
    /// Refuse missing authority, unavailable storage or a collision with
    /// different decision, request or intent bytes. No attempt may follow
    /// a failed reservation. The sender returns the cause of any
    /// unconfirmed outcome, including a lost reply.
    fn reserve<'a>(
        &'a mut self,
        effect: &'a Effect<'_>,
    ) -> Result<Reservation<impl FnOnce() -> Result<Resolution, Error> + 'a>, Error>;

    /// Durably bind definitive evidence to an existing reservation.
    /// Repeating an identical settlement must succeed.
    ///
    /// # Errors
    /// Refuse missing claims, outcomes without independent destination
    /// evidence, conflicting evidence and storage failures.
    fn settle(&mut self, key: EffectKey, outcome: Resolution) -> Result<(), Error>;

    /// Independently authorize a lookup of an existing reservation. Return
    /// its settled outcome or check the destination for definitive evidence.
    /// Never create a claim, release one or initiate delivery here.
    ///
    /// # Errors
    /// Refuse unauthorized, absent, unavailable or uncertain evidence.
    fn lookup(&mut self, key: EffectKey) -> Result<Resolution, Error>;
}

impl EffectKey {
    /// Resolve an uncertain attempt by key alone, without an execution
    /// result, payload or dispatch permit.
    ///
    /// # Errors
    /// Propagate lookup and settlement failures. Keep any pending claim.
    pub fn reconcile(self, host: &mut impl EffectHost) -> Result<Resolution, Error> {
        let outcome = host.lookup(self)?;
        host.settle(self, outcome)?;
        Ok(outcome)
    }
}

impl Results {
    /// Request one separately authorized attempt for the given ordinal.
    /// Only a fresh reservation can enter the external sender. Preserve
    /// uncertain results for key-only reconciliation.
    ///
    /// # Errors
    /// Refuse a missing ordinal or a failed authorization or reservation
    /// before any send. Failures after reservation give `Delivery::Uncertain`.
    pub fn dispatch(&self, ordinal: u64, host: &mut impl EffectHost) -> Result<Delivery, Error> {
        let index = usize::try_from(ordinal).map_err(|_| Error::Invalid)?;
        let (label, bytes) = self.staged.intents.get(index).ok_or(Error::Invalid)?;
        let key = EffectKey {
            release: self.head.release,
            invocation: self.head.request.invocation,
            ordinal,
        };
        let effect = Effect {
            key,
            head: &self.head,
            record: self.record(),
            label,
            bytes: bytes.as_ref(),
        };
        let attempt = match host.reserve(&effect)? {
            Reservation::Settled(outcome) => return Ok(Delivery::Settled(outcome)),
            Reservation::Pending => Err(Error::Unproven),
            Reservation::Fresh(send) => send(),
        };
        let result = attempt.and_then(|outcome| {
            host.settle(key, outcome)?;
            Ok(outcome)
        });
        Ok(match result {
            Ok(outcome) => Delivery::Settled(outcome),
            Err(cause) => Delivery::Uncertain { key, cause },
        })
    }
}
