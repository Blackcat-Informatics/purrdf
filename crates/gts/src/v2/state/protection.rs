// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Fixed-length epoch protection. The host owns global per-secret usage.
//! A failed authentication reservation is never released by Drop.

use super::{Bank, Digest, Error, Meter};
use crate::v2::sealing::hmac;
use purrdf_aes::Aes256GcmSiv;
use purrdf_ed25519::constant_time_eq;
use purrdf_hash::{SecretArray, wipe_secret};
use purrdf_lex::cbor::head;
use std::io::{self, Write as _};

/// The maximum number of private writes under one epoch secret.
pub const ENCRYPTIONS: u64 = 1_u64 << 32;
/// The maximum number of failed opens under one epoch secret.
pub const FAILURES: u64 = 1024;

/// Per-secret warning levels for the protected ledger.
#[derive(Clone, Copy, Default, Debug)]
pub struct Thresholds {
    encryptions: u64,
    failures: u64,
}

impl Thresholds {
    /// Set inclusive remaining allowances. The default warns at zero.
    ///
    /// # Errors
    /// Reject levels outside the lifetime limits of this construction.
    pub const fn new(encryptions: u64, failures: u64) -> Result<Self, Error> {
        if encryptions > ENCRYPTIONS || failures > FAILURES {
            return Err(Error::Invalid);
        }
        Ok(Self {
            encryptions,
            failures,
        })
    }
}

/// One lifetime counter, visible only to the authorized custodian.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Allowance {
    /// The protected ledger cannot establish the count.
    Unknown,
    /// Remaining uses above the warning level.
    Available(u64),
    /// Remaining uses at or below the configured warning level.
    Warning(u64),
}

impl std::fmt::Debug for Allowance {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Allowance").finish_non_exhaustive()
    }
}

impl Allowance {
    fn classify(value: Option<u64>, maximum: u64, threshold: u64) -> Self {
        match value.filter(|&n| n <= maximum) {
            None => Self::Unknown,
            Some(n) if n <= threshold => Self::Warning(n),
            Some(n) => Self::Available(n),
        }
    }

    const fn permits(self, needed: u64) -> bool {
        match self {
            Self::Unknown => false,
            Self::Warning(n) | Self::Available(n) => n >= needed,
        }
    }
}

/// A protected ledger observation. Never disclose it to a guest or a reader.
#[derive(Clone, Copy)]
pub struct CustodyReport {
    /// Remaining lifetime encryptions.
    pub encryptions: Allowance,
    /// Remaining failed opens, excluding outstanding reservations.
    pub failures: Allowance,
    /// Decision that failed private verification during this observation.
    pub lost: Option<Bank>,
}

impl std::fmt::Debug for CustodyReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CustodyReport").finish_non_exhaustive()
    }
}

/// An atomic, durable ledger for one actual secret, shared by every holder
/// and alias outside the rollback domain of the file.
pub trait Reservations {
    /// Read the remaining encryption and failed-open allowances. Use
    /// `None` for each unknown count. Include interrupted reservations.
    fn remaining(&self) -> (Option<u64>, Option<u64>);

    /// Signal only the authorized custodian. Deliver warnings durably
    /// with the reservation, including in crash recovery. Never log them.
    fn report(&mut self, observation: CustodyReport);

    /// Reserve the full transaction before its first encryption. Never refund.
    ///
    /// # Errors
    /// Report storage failures. Recheck atomically and return false for
    /// unknown or insufficient allowance, even after a positive snapshot.
    fn encryptions(&mut self, count: u64) -> io::Result<bool>;

    /// Reserve one failed open against [`FAILURES`] before authentication.
    /// The returned token names exactly this durable reservation.
    ///
    /// # Errors
    /// Report storage failures. Return `None` for unknown or exhausted
    /// allowance when the atomic reservation is attempted.
    fn opening(&mut self) -> io::Result<Option<u64>>;

    /// Release a reservation after commitment, tag and padding verify.
    ///
    /// # Errors
    /// Report any failure to establish the durable release.
    fn verified(&mut self, token: u64) -> io::Result<()>;
}

/// A custodian that binds an independent secret to this exact ledger.
/// The creation record must uniquely identify the assignment and persist
/// across restarts, outside the rollback domain of both files.
pub trait Provisioning: Reservations {
    /// Obtain the secret and its opaque creation record. Verify that the
    /// secret belongs exclusively to this epoch and ledger across holders
    /// and has never served as a P8 or another epoch key.
    ///
    /// # Errors
    /// Reject an unknown assignment, alias or missing creation evidence.
    fn acquire(&mut self, name: Digest) -> Result<(SecretArray<u8, 32>, Digest), Error>;
}

/// An independent epoch key with its protected host ledger. Never place
/// the secret or the ledger contents in an archive.
pub struct EpochKey<'a> {
    creation: Option<Digest>,
    name: Digest,
    secret: SecretArray<u8, 32>,
    counts: &'a mut dyn Reservations,
    thresholds: Thresholds,
}

impl std::fmt::Debug for EpochKey<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EpochKey").finish_non_exhaustive()
    }
}

impl<'a> EpochKey<'a> {
    /// Bind a fresh secret to the one ledger enforcing its shared limits.
    /// Use a distinct secret for every instance and epoch.
    #[must_use]
    pub fn new(
        name: Digest,
        secret: SecretArray<u8, 32>,
        counts: &'a mut dyn Reservations,
        thresholds: Thresholds,
    ) -> Self {
        Self {
            creation: None,
            name,
            secret,
            counts,
            thresholds,
        }
    }

    /// Acquire the assigned key from its atomic ledger for a handoff.
    /// Use the same custodian to reopen it after an interruption.
    ///
    /// # Errors
    /// Return the custodian's refusal to establish the assignment.
    pub fn provisioned(
        name: Digest,
        ledger: &'a mut dyn Provisioning,
        thresholds: Thresholds,
    ) -> Result<Self, Error> {
        let (secret, creation) = ledger.acquire(name)?;
        Ok(Self {
            name,
            secret,
            counts: ledger,
            thresholds,
            creation: Some(creation),
        })
    }

    pub(super) fn creation(&self) -> Result<Digest, Error> {
        self.creation.ok_or(Error::Denied)
    }

    pub(super) fn require_fresh(&mut self) -> Result<(), Error> {
        let counts = self.report(None);
        if !counts.encryptions.permits(ENCRYPTIONS) || !counts.failures.permits(FAILURES) {
            return Err(Error::KeyCapacity);
        }
        Ok(())
    }

    fn report(&mut self, lost: Option<Bank>) -> CustodyReport {
        let (encryptions, failures) = self.counts.remaining();
        let report = CustodyReport {
            encryptions: Allowance::classify(encryptions, ENCRYPTIONS, self.thresholds.encryptions),
            failures: Allowance::classify(failures, FAILURES, self.thresholds.failures),
            lost,
        };
        self.counts.report(report);
        report
    }

    pub(super) fn decision_loss(&mut self, bank: Bank) {
        self.report(Some(bank));
    }

    pub(super) fn reserve<'key>(
        &'key mut self,
        count: u64,
        random: &'key mut dyn FnMut() -> Result<[u8; 32], crate::writer::RandomnessError>,
    ) -> Result<Writer<'key, 'a>, Error> {
        if !self.report(None).encryptions.permits(count) {
            return Err(Error::KeyCapacity);
        }
        let reservation = self.counts.encryptions(count);
        self.report(None);
        if !reservation.map_err(Error::Usage)? {
            return Err(Error::KeyCapacity);
        }
        Ok(Writer {
            key: self,
            random,
            remaining: count,
        })
    }

    pub(super) fn check(&self, name: Digest) -> Result<(), Error> {
        if self.name == name {
            Ok(())
        } else {
            Err(Error::Opaque)
        }
    }

    pub(super) fn independent(&self, other: &EpochKey<'_>) -> bool {
        self.name != other.name && !constant_time_eq(&self.secret[..], &other.secret[..])
    }

    fn aad(&self, opener: &Digest, content: &[u8]) -> Result<Vec<u8>, Error> {
        let mut out = crate::v2::writer::Buffer::default();
        head::write_head(&mut out, head::ARRAY, 4)?;
        head::write_text(&mut out, "gts2 private page")?;
        head::write_bytes(&mut out, opener)?;
        out.write_all(content)?;
        head::write_bytes(&mut out, &self.name)?;
        Ok(out.into_inner())
    }

    pub(super) fn open(
        &mut self,
        opener: &Digest,
        content: &[u8],
        stored: &[u8],
        length: usize,
        meter: &mut Meter,
    ) -> Result<Option<Plain>, Error> {
        if stored.len() != length.next_multiple_of(256) + 80 {
            return Err(Error::Invalid);
        }
        let aad = self.aad(opener, content)?;
        let (salt, rest) = stored.split_at(32);
        let (sealed, commitment) = rest.split_at(rest.len() - 32);
        let (body, tag) = sealed.split_at(sealed.len() - 16);
        let mut plain = Plain(super::copy(body)?);
        meter.copied(body.len() as u64);
        // Preflight the full budget before spending a lifetime reservation.
        reserve_open(&mut meter.preview(), content.len(), length)?;
        if !self.report(None).failures.permits(1) {
            return Err(Error::KeyCapacity);
        }
        let reservation = self.counts.opening();
        self.report(None);
        let token = reservation
            .map_err(Error::Usage)?
            .ok_or(Error::KeyCapacity)?;
        debit_derivation(meter, aad.len())?;
        let derived = Keys::derive(&self.secret, salt, &aad);
        debit_commitment(meter, aad.len(), body.len())?;
        let check = hmac(&derived.commitment[..], &[&aad, salt, sealed]);
        if !constant_time_eq(&check[..], commitment) {
            return Ok(None);
        }
        debit_cipher(meter, aad.len(), body.len())?;
        let cipher = Aes256GcmSiv::new(&derived.key);
        if cipher
            .decrypt_in_place_detached(
                &derived.nonce,
                &aad,
                &mut plain.0,
                &tag.as_chunks::<16>().0[0],
            )
            .is_err()
        {
            return Ok(None);
        }
        if plain.0[length..].iter().any(|&b| b != 0) {
            return Ok(None);
        }
        let verified = self.counts.verified(token);
        self.report(None);
        verified.map_err(Error::Usage)?;
        plain.0.truncate(length);
        Ok(Some(plain))
    }
}

pub(super) struct Plain(pub(super) Vec<u8>);
impl AsRef<[u8]> for Plain {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}
impl Drop for Plain {
    fn drop(&mut self) {
        wipe_secret(&mut self.0);
    }
}

pub(super) struct Writer<'key, 'a> {
    key: &'key EpochKey<'a>,
    random: &'key mut dyn FnMut() -> Result<[u8; 32], crate::writer::RandomnessError>,
    remaining: u64,
}

impl Writer<'_, '_> {
    pub(super) fn seal(
        &mut self,
        opener: &Digest,
        content: &[u8],
        bytes: &[u8],
        meter: &mut Meter,
    ) -> Result<Vec<u8>, Error> {
        self.remaining = self.remaining.checked_sub(1).ok_or(Error::Denied)?;
        let padded = bytes.len().next_multiple_of(256);
        let aad = self.key.aad(opener, content)?;
        let salt = (self.random)().map_err(Error::Entropy)?;
        debit_derivation(meter, aad.len())?;
        let derived = Keys::derive(&self.key.secret, &salt, &aad);
        let cipher = Aes256GcmSiv::new(&derived.key);
        debit_cipher(meter, aad.len(), padded)?;
        let mut stored = Vec::new();
        stored.try_reserve_exact(padded + 80)?;
        stored.extend(salt);
        stored.extend_from_slice(bytes);
        meter.copied(bytes.len() as u64);
        stored.resize(32 + padded, 0);
        let Ok(tag) = cipher.encrypt_in_place_detached(&derived.nonce, &aad, &mut stored[32..])
        else {
            wipe_secret(&mut stored);
            return Err(Error::Invalid);
        };
        stored.extend(tag);
        debit_commitment(meter, aad.len(), padded)?;
        let commitment = hmac(&derived.commitment[..], &[&aad, &stored]);
        stored.extend_from_slice(&commitment[..]);
        Ok(stored)
    }
}

struct Keys {
    key: SecretArray<u8, 32>,
    nonce: SecretArray<u8, 12>,
    commitment: SecretArray<u8, 32>,
}

impl Keys {
    fn derive(secret: &Digest, salt: &[u8], aad: &[u8]) -> Self {
        let prk = hmac(salt, &[secret]);
        let key = hmac(&prk[..], &[aad, &[1]]);
        let second = hmac(&prk[..], &[&key[..], aad, &[2]]);
        let third = hmac(&prk[..], &[&second[..], aad, &[3]]);
        let mut nonce = SecretArray::new([0; 12]);
        nonce.copy_from_slice(&second[..12]);
        let mut commitment = SecretArray::new([0; 32]);
        commitment[..20].copy_from_slice(&second[12..]);
        commitment[20..].copy_from_slice(&third[..12]);
        Self {
            key,
            nonce,
            commitment,
        }
    }
}

pub(super) fn reserve_open(meter: &mut Meter, content: usize, length: usize) -> Result<(), Error> {
    // Record head, "gts2 private page" and two encoded 32-byte names.
    let ad = 1 + 18 + 34 + content + 34;
    let padded = length.next_multiple_of(256);
    debit_derivation(meter, ad)?;
    debit_commitment(meter, ad, padded)?;
    debit_cipher(meter, ad, padded)
}

fn debit_derivation(meter: &mut Meter, ad: usize) -> Result<(), Error> {
    let info = ad as u64;
    for length in [32, info + 1, info + 33, info + 33] {
        meter.hash(length)?;
    }
    Ok(())
}
fn debit_commitment(meter: &mut Meter, ad: usize, padded: usize) -> Result<(), Error> {
    meter.hash((ad + 32 + padded + 16) as u64)
}
fn debit_cipher(meter: &mut Meter, ad: usize, padded: usize) -> Result<(), Error> {
    meter.hash((ad + padded) as u64)
}
