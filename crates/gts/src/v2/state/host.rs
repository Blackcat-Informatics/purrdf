// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Synchronous range and key callbacks for language bindings. Preserve the
//! first host exception even across infallible ledger notifications.

use super::{
    Admission, Allowance, Bank, CustodyReport, Digest, Disclosure, EpochKey, Error, FieldRequest,
    Membership, Meter, Page, PageGrant, Previous, RangePin, RangeSource, Release, Reservations,
    Thresholds,
};
use super::{DecisionPin, Head, RequestId, ValueName};
use crate::v2::ReadLimits;
use purrdf_model::layout::Value;
use std::{cell::Cell, io};

pub use purrdf_hash::SecretArray;

/// Maximum encoded size of each compact proof accepted by a binding.
/// Check both supplied records before admission or callbacks.
pub const MAX_PROOF_BYTES: usize = super::directory::MAX_PROOF;

/// An operation on one independently pinned representation.
#[derive(Clone, Copy, Debug)]
pub enum Query<'a> {
    /// Obtain one authorized logical page.
    Page(usize, Membership<'a>),
    /// Obtain one field, including its presence check.
    Field(FieldRequest<'a>),
    /// Recover the file and disclose the compact proof for this coordinate.
    Proof(usize),
}

/// Result of an authorized operation. Copy only the granted information.
#[derive(Clone, Copy)]
pub enum Verified<'a> {
    /// The authorized page and its membership evidence.
    Page(&'a Page),
    /// The admitted field element or its absence.
    Field(Option<Value<'a>>),
    /// Directory proof with neighbouring identifiers.
    Proof(&'a [u8]),
}
purrdf_hash::debug_non_exhaustive!(Verified<'_> {});

impl Disclosure {
    /// Language binding operands for the exact scope. Only a field has an index.
    #[must_use]
    pub const fn operands(self) -> (&'static str, u64, Option<u64>) {
        match self {
            Self::Page(i) => ("page", i as u64, None),
            Self::Proof(i) => ("proof", i as u64, None),
            Self::Field(a) => ("field", a.field, Some(a.index)),
        }
    }
}

/// Host callbacks for one immutable snapshot or one shared lock. Keep
/// the host and any private key ledger inside the trusted verifier. Bind
/// the independently trusted decision, release prefix, recipient and
/// representation to this operation before calling [`Trusted::execute`].
pub trait Callbacks {
    /// The original exception raised by a callback.
    type Exception;

    /// Recheck the pinned scope before a read or disclosure. Return false
    /// on revocation. A proof also needs internal full recovery authority.
    ///
    /// # Errors
    /// Return the original exception on host failure.
    fn authorize(&self, grant: &PageGrant, scope: Disclosure) -> Result<bool, Self::Exception>;

    /// Fetch exactly the requested bytes with a conditional read. Supply
    /// the observed pin for that response or none for a missing extent.
    ///
    /// # Errors
    /// Return the original exception on a failed fetch.
    fn fetch(
        &self,
        pin: RangePin,
        offset: u64,
        bytes: &mut [u8],
    ) -> Result<Option<RangePin>, Self::Exception>;

    /// Obtain the secret for this epoch from the custodian or none when unavailable.
    ///
    /// # Errors
    /// Return any host failure without emitting the secret or logging its bytes.
    fn key(&self, name: Digest) -> Result<Option<SecretArray<u8, 32>>, Self::Exception>;

    /// Observe the remaining failed opens for this secret across all holders.
    ///
    /// # Errors
    /// Return any host failure. An unknown allowance blocks authentication.
    fn remaining(&self) -> Result<Option<u64>, Self::Exception>;

    /// Durably reserve one potential failed open. Return none at exhaustion.
    ///
    /// # Errors
    /// Return any failure to establish the reservation.
    fn opening(&self) -> Result<Option<u64>, Self::Exception>;

    /// Refund exactly one successful open by its unique reservation token.
    ///
    /// # Errors
    /// Return any failure to confirm the refund.
    fn verified(&self, token: u64) -> Result<(), Self::Exception>;

    /// Notify only the custodian of the failed-open allowance and any
    /// private decision loss. Enforce configured warnings in the custodian.
    ///
    /// # Errors
    /// Report a failed notification even after a successful refund.
    fn report(&self, remaining: Option<u64>, lost: Option<Bank>) -> Result<(), Self::Exception>;
}

struct Session<'a, H: Callbacks> {
    host: &'a H,
    failure: Cell<Option<H::Exception>>,
}

impl<H: Callbacks> Session<'_, H> {
    fn key_for<'a>(
        &self,
        release: &Release<'_>,
        grant: &PageGrant,
        ledger: &'a mut dyn Reservations,
        scope: Disclosure,
    ) -> Result<Option<EpochKey<'a>>, Error> {
        self.authorize(grant, scope)?;
        let Some(name) = release.definition.key else {
            return Ok(None);
        };
        Ok(self
            .call(|h| h.key(name))
            .map_err(Error::Usage)?
            .map(|secret| EpochKey::new(name, secret, ledger, Thresholds::default())))
    }

    fn call<T>(&self, f: impl FnOnce(&H) -> Result<T, H::Exception>) -> io::Result<T> {
        if let Some(failure) = self.failure.take() {
            self.failure.set(Some(failure));
            return Err(io::ErrorKind::Interrupted.into());
        }
        f(self.host).map_err(|cause| {
            self.failure.set(Some(cause));
            io::Error::other("working state host callback failed")
        })
    }
}

impl<H: Callbacks> RangeSource for &Session<'_, H> {
    fn authorize(&self, grant: &PageGrant, scope: Disclosure) -> Result<(), Error> {
        self.call(|h| h.authorize(grant, scope))?
            .then_some(())
            .ok_or(Error::Denied)
    }
    fn read(&mut self, pin: RangePin, at: u64, output: &mut [u8]) -> io::Result<RangePin> {
        self.call(|h| h.fetch(pin, at, output))?
            .ok_or_else(|| io::ErrorKind::UnexpectedEof.into())
    }
}

impl<H: Callbacks> Reservations for &Session<'_, H> {
    fn remaining(&self) -> (Option<u64>, Option<u64>) {
        // A callback exception is held by the session until the binding
        // can rethrow it. Unknown capacity prevents a subsequent opening.
        (None, self.call(H::remaining).unwrap_or(None))
    }
    fn report(&mut self, observation: CustodyReport) {
        let count = match observation.failures {
            Allowance::Available(n) | Allowance::Warning(n) => Some(n),
            Allowance::Unknown => None,
        };
        // The session retains a thrown notification for the caller.
        let _notification = self.call(|h| h.report(count, observation.lost));
    }
    fn encryptions(&mut self, _: u64) -> io::Result<bool> {
        Err(io::ErrorKind::PermissionDenied.into())
    }
    fn opening(&mut self) -> io::Result<Option<u64>> {
        self.call(H::opening)
    }
    fn verified(&mut self, token: u64) -> io::Result<()> {
        self.call(|h| h.verified(token))
    }
}

/// A separately trusted recovery with the predecessor pins for a nonzero epoch.
#[derive(Clone, Copy, Debug)]
pub struct Trusted {
    /// Exact scope of the independent recovery or attestation.
    pub grant: PageGrant,
    /// Immediate predecessor for a nonzero epoch.
    pub previous: Option<Previous>,
}

impl<'a> Query<'a> {
    /// Decode the language binding arguments. A missing value proof
    /// selects the full directory. Supply an explicit second method
    /// exactly when the presence bit lies on a different page.
    ///
    /// # Errors
    /// Reject an unknown operation, extraneous operands or an index
    /// outside the page range.
    pub fn parse(
        kind: &str,
        position: u64,
        index: Option<u64>,
        proof: Option<&'a [u8]>,
        presence: Option<Membership<'a>>,
    ) -> Result<Self, Error> {
        let method = proof.map_or(Membership::Directory, Membership::Compact);
        match (kind, index, presence) {
            ("field", Some(index), presence) => Ok(Self::Field(FieldRequest {
                field: position,
                index,
                value: method,
                presence,
            })),
            ("page", None, None) if position < 4096 => Ok(Self::Page(
                usize::try_from(position).map_err(|_| Error::Invalid)?,
                method,
            )),
            ("proof", None, None) if position < 4096 && proof.is_none() => Ok(Self::Proof(
                usize::try_from(position).map_err(|_| Error::Invalid)?,
            )),
            _ => Err(Error::Invalid),
        }
    }
}

mod receipt;
pub use receipt::{ReceiptEvidence, ReceiptScope};

struct Pins<D, N> {
    digest: D,
    number: N,
}

impl<E, D, N> Pins<D, N>
where
    D: Fn(&str) -> Result<Digest, E>,
    N: Fn(&str) -> Result<u64, E>,
{
    fn pin(&self, name: &str, size: &str) -> Result<ValueName, E> {
        Ok(ValueName {
            digest: (self.digest)(name)?,
            length: (self.number)(size)?,
        })
    }
    fn admission(&self, epoch: u64) -> Result<Admission, E> {
        Ok(Admission {
            release: (self.digest)("release")?,
            definition: self.pin("definition", "definition_length")?,
            previous: if epoch == 0 {
                None
            } else {
                Some(Previous {
                    definition: self.pin("previous_definition", "previous_definition_length")?,
                    manifest: self.pin("previous_manifest", "previous_manifest_length")?,
                })
            },
        })
    }
    fn head(&self, admission: Admission, epoch: u64) -> Result<Head, E> {
        let digest = &self.digest;
        Ok(Head {
            release: admission.release,
            definition: admission.definition,
            instance: digest("instance")?,
            epoch,
            generation: (self.number)("generation")?,
            identifier: digest("decision")?,
            image: digest("image")?,
            manifest: self.pin("manifest", "manifest_length")?,
            request: RequestId {
                invocation: digest("invocation")?,
                digest: digest("request")?,
            },
        })
    }
}

impl Trusted {
    /// Capture a host record by value. The host must obtain all pins
    /// independently of the storage object. A nonzero epoch also needs
    /// the preceding definition and manifest.
    ///
    /// # Errors
    /// Preserve a host field failure or reject an invalid bank.
    pub fn capture<E>(
        digest: impl Fn(&str) -> Result<Digest, E>,
        number: impl Fn(&str) -> Result<u64, E>,
        invalid: impl FnOnce() -> E,
    ) -> Result<Self, E> {
        let bank = match number("bank")? {
            0 => Bank::Zero,
            1 => Bank::One,
            _ => return Err(invalid()),
        };
        let epoch = number("epoch")?;
        let pins = Pins {
            digest: &digest,
            number: &number,
        };
        let admission = pins.admission(epoch)?;
        let head = pins.head(admission, epoch)?;
        Ok(Self {
            grant: PageGrant {
                decision: DecisionPin { head, bank },
                audience: digest("audience")?,
                file: RangePin {
                    identity: digest("identity")?,
                    length: number("length")?,
                    validator: digest("validator")?,
                },
            },
            previous: admission.previous,
        })
    }

    /// Admit the immutable prefix and run one selective read or proof production.
    /// Keep the original host exception in `exception` for the binding to
    /// attach to a native failure. No callback exception can release a value.
    ///
    /// # Errors
    /// Return admission, storage, authority, resource and integrity failures
    /// with the accumulated charges in `meter`.
    #[expect(
        clippy::too_many_arguments,
        reason = "the operation keeps callback ownership, P7 limits and P12 charges separate"
    )]
    pub fn execute<T, H: Callbacks>(
        &self,
        prefix: &[u8],
        limits: ReadLimits,
        query: Query<'_>,
        host: &H,
        meter: &mut Meter,
        exception: &mut Option<H::Exception>,
        consume: impl FnOnce(Verified<'_>) -> T,
    ) -> Result<T, Error> {
        *exception = None;
        let grant = &self.grant;
        let head = grant.decision.head;
        let admission = Admission {
            release: head.release,
            definition: head.definition,
            previous: self.previous,
        };
        let release = Release::admit(prefix, admission, limits, meter)?;
        grant.check_release(&release)?;
        let session = Session {
            host,
            failure: Cell::new(None),
        };
        let mut source = &session;
        let mut ledger = &session;
        let result = (|| match query {
            Query::Page(i, _) | Query::Proof(i) if i >= release.definition.pages.len() => {
                Err(Error::Invalid)
            }
            Query::Page(i, method) => {
                let mut key = session.key_for(&release, grant, &mut ledger, Disclosure::Page(i))?;
                let page =
                    grant.read_page(&release, &mut source, i, method, key.as_mut(), meter)?;
                Ok(consume(Verified::Page(&page)))
            }
            Query::Field(request) => {
                let field = request.resolve(&release, meter)?;
                let mut key = session.key_for(
                    &release,
                    grant,
                    &mut ledger,
                    Disclosure::Field(field.access),
                )?;
                grant.read_resolved(
                    &release,
                    &mut source,
                    &field,
                    key.as_mut(),
                    meter,
                    |value| consume(Verified::Field(value)),
                )
            }
            Query::Proof(i) => {
                let mut key =
                    session.key_for(&release, grant, &mut ledger, Disclosure::Proof(i))?;
                let proof = grant.prove_page(&release, &mut source, i, key.as_mut(), meter)?;
                Ok(consume(Verified::Proof(proof.bytes())))
            }
        })();
        *exception = session.failure.into_inner();
        result
    }
}
