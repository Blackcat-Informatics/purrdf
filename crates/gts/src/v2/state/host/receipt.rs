// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Shared binding boundary for original requests and independent receipt evidence.

use super::super::{
    Action, Admission, Change, Current, Digest, Error, Finding, Freshness, Head, Invocation, Meter,
    ReceiptCheck, ReceiptGrant, ReceiptReport, Release, Request, Resource, ValueName,
    definition::pin,
};
use super::Pins;
use crate::v2::{ReadLimits, SignatureInputs, fields::Fields};

/// Independently sourced receipt policy and witnesses. Keep this record
/// separate from every byte stream subject to verification.
#[derive(Clone, Copy)]
pub struct ReceiptScope<'a> {
    admission: Admission,
    epoch: u64,
    receipt: ValueName,
    purpose: &'a str,
    time: i64,
    grant: Option<ReceiptGrant<'a>>,
    publication: Option<Head>,
    current: Option<Current>,
}
purrdf_hash::debug_non_exhaustive!(['a] ReceiptScope<'a> {});

/// Original objects in the protected verifier. Each read uses its own
/// P7 limits. All objects share one P12 meter.
#[derive(Clone, Copy)]
pub struct ReceiptEvidence<'a> {
    /// Immutable original release.
    pub prefix: &'a [u8],
    /// Complete immutable carrier including the covering commit.
    pub carrier: &'a [u8],
    /// Exact P1 request, excluding the local recovery mode.
    pub request: &'a [u8],
    /// Logical image at publication.
    pub image: &'a [u8],
    /// Unsigned frozen manifest at publication.
    pub manifest: &'a [u8],
}
purrdf_hash::debug_non_exhaustive!(['a] ReceiptEvidence<'a> {});

impl ReceiptEvidence<'_> {
    /// Bound the combined input before copying any private object into
    /// the verifier. The individual operations charge the consumed bytes.
    ///
    /// # Errors
    /// Return the cumulative request on refusal or an arithmetic overflow.
    pub fn check_lengths(lengths: [usize; 5], meter: &Meter) -> Result<(), Error> {
        let total = lengths.into_iter().try_fold(0_u64, |sum, size| {
            sum.checked_add(size as u64).ok_or(Error::Overflow)
        })?;
        meter.reserve(Resource::Input, total)?;
        Ok(())
    }
}

impl<'a> ReceiptScope<'a> {
    /// Capture trusted policy for one release and epoch. Supply the
    /// granted purpose separately from the requested use. Supply publication
    /// evidence and a current witness independently.
    ///
    /// # Errors
    /// Preserve any field access or type error from the binding.
    pub fn capture<E>(
        purpose: &'a str,
        grant_purpose: Option<&'a str>,
        digest: impl Fn(&str) -> Result<Digest, E>,
        number: impl Fn(&str) -> Result<u64, E>,
        time: impl Fn(&str) -> Result<i64, E>,
        flag: impl Fn(&str) -> Result<bool, E>,
    ) -> Result<Self, E> {
        let pins = Pins {
            digest: &digest,
            number: &number,
        };
        let epoch = number("epoch")?;
        let admission = pins.admission(epoch)?;
        let grant = if let Some(granted) = grant_purpose {
            Some(ReceiptGrant {
                signer: digest("signer")?,
                purpose: granted,
                audience: digest("audience")?,
                release: admission.release,
                instance: digest("grant_instance")?,
                epoch,
                from: time("valid_from")?,
                through: time("valid_through")?,
                rely_on_signer: flag("rely_on_signer")?,
            })
        } else {
            None
        };
        let publication = if flag("publication")? {
            Some(pins.head(admission, epoch)?)
        } else {
            None
        };
        let current = if flag("current")? {
            Some(Current {
                instance: digest("current_instance")?,
                epoch: number("current_epoch")?,
                generation: number("current_generation")?,
                manifest: pins.pin("current_manifest", "current_manifest_length")?,
                decision: if flag("witnessed_decision")? {
                    Some(digest("current_decision")?)
                } else {
                    None
                },
            })
        } else {
            None
        };
        Ok(Self {
            admission,
            epoch,
            receipt: pins.pin("receipt", "receipt_length")?,
            purpose,
            time: time("time")?,
            grant,
            publication,
            current,
        })
    }

    /// Verify the original signed bytes and return the six independent
    /// judgments. Key custody and trust remain separate from the grant.
    ///
    /// # Errors
    /// Reject a malformed request, unrelated release, unavailable content
    /// or exhausted verification budget.
    pub fn verify(
        &self,
        evidence: ReceiptEvidence<'_>,
        limits: ReadLimits,
        keys: &SignatureInputs<'_>,
        meter: &mut Meter,
    ) -> Result<ReceiptReport, Error> {
        let release = Release::admit(evidence.prefix, self.admission, limits, meter)?;
        if self.epoch != release.definition.epoch {
            return Err(Error::Mismatch);
        }
        let mut arguments = Arguments::default();
        let request = decode(evidence.request, &mut arguments, meter)?;
        let check = ReceiptCheck {
            receipt: self.receipt,
            purpose: self.purpose,
            request: &request,
            image: evidence.image,
            manifest: evidence.manifest,
            time: self.time,
            grant: self.grant,
            publication: self.publication,
            current: self.current,
        };
        release.verify_receipt(evidence.carrier, &check, limits, keys, meter)
    }
}

#[derive(Default)]
struct Arguments<'a> {
    changes: Vec<Change<'a>>,
    inputs: Vec<&'a [u8]>,
    observations: Vec<&'a [u8]>,
}

fn values<'a>(
    fields: &mut Fields<'a>,
    list: &mut Vec<&'a [u8]>,
    prior: u64,
    meter: &mut Meter,
) -> Result<(), Error> {
    let count = fields.array()?;
    super::super::request::list_size(count)?;
    meter.reserve(
        Resource::Fields,
        prior.checked_add(count).ok_or(Error::Overflow)?,
    )?;
    if count > fields.remaining().len() as u64 {
        return Err(Error::Invalid);
    }
    meter.debit(
        Resource::Work,
        count.checked_mul(16).ok_or(Error::Overflow)?,
    )?;
    list.try_reserve_exact(usize::try_from(count).map_err(|_| Error::Overflow)?)?;
    for _ in 0..count {
        list.push(fields.bytes()?);
    }
    Ok(())
}

fn decode<'a>(
    bytes: &'a [u8],
    arguments: &'a mut Arguments<'a>,
    meter: &mut Meter,
) -> Result<Request<'a>, Error> {
    // Identity verification charges the original request. Bound this
    // additional parsing pass before using any declared change count.
    meter.reserve(Resource::Input, bytes.len() as u64)?;
    meter.debit(Resource::Work, bytes.len() as u64)?;
    let mut fields = Fields::new(bytes);
    fields.record(7)?;
    let release = *fields.fixed_bytes()?;
    let definition = pin(&mut fields)?;
    let expected = fields.uint()?;
    let invocation = *fields.fixed_bytes()?;
    let actor = *fields.fixed_bytes()?;
    let audience = *fields.fixed_bytes()?;
    fields.record(2)?;
    let action = match fields.text()? {
        "changes" => {
            decode_changes(&mut fields, &mut arguments.changes, meter)?;
            Action::Changes(&arguments.changes)
        }
        "invoke" => {
            fields.record(4)?;
            let operation = fields.text()?;
            let descriptor = *fields.fixed_bytes()?;
            values(&mut fields, &mut arguments.inputs, 0, meter)?;
            values(
                &mut fields,
                &mut arguments.observations,
                arguments.inputs.len() as u64,
                meter,
            )?;
            Action::Invoke(Invocation {
                operation,
                descriptor,
                inputs: &arguments.inputs,
                observations: &arguments.observations,
            })
        }
        _ => return Err(Error::Unsupported),
    };
    fields.finish()?;
    Ok(Request {
        release,
        definition,
        expected,
        invocation,
        actor,
        audience,
        action,
    })
}

fn decode_changes<'a>(
    fields: &mut Fields<'a>,
    changes: &mut Vec<Change<'a>>,
    meter: &mut Meter,
) -> Result<(), Error> {
    let count = fields.array()?;
    // A triple with two one-byte integers and an absent value takes five bytes.
    if count == 0 || count > fields.remaining().len() as u64 / 5 {
        return Err(Error::Invalid);
    }
    meter.reserve(Resource::Fields, count)?;
    meter.debit(
        Resource::Work,
        count.checked_mul(32).ok_or(Error::Overflow)?,
    )?;
    changes.try_reserve_exact(usize::try_from(count).map_err(|_| Error::Overflow)?)?;
    for _ in 0..count {
        fields.record(3)?;
        changes.push(Change {
            field: fields.uint()?,
            index: fields.uint()?,
            value: fields.option(Fields::bytes)?,
        });
    }
    Ok(())
}

impl ReceiptReport {
    /// Stable binding field names and outcomes, independent of debug formatting.
    #[must_use]
    pub const fn judgments(self) -> [(&'static str, &'static str); 6] {
        const fn name(finding: Finding) -> &'static str {
            match finding {
                Finding::Verified => "verified",
                Finding::Attested => "attested",
                Finding::Invalid => "invalid",
                Finding::Untrusted => "untrusted",
                Finding::Unavailable => "unavailable",
                Finding::Incomplete => "incomplete",
                Finding::Mismatch => "mismatch",
                Finding::Conflict => "conflict",
            }
        }
        let freshness = match self.freshness {
            Freshness::Current => "current",
            Freshness::Stale => "stale",
            Freshness::Unknown => "unknown",
            Freshness::Invalid => "invalid",
        };
        [
            ("signature", name(self.signature)),
            ("authority", name(self.authority)),
            ("request", name(self.request)),
            ("image", name(self.image)),
            ("decision", name(self.decision)),
            ("freshness", freshness),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v2::state::Charges;
    use purrdf_lex::cbor::{Value, encode};

    #[test]
    fn invocation_receipt_binds_ordered_host_observations_and_the_entire_request() {
        let mut meter = Meter::new(Charges {
            values: [1 << 24; 10],
        });
        let id = |n| Value::Bytes(vec![n; 32]);
        let wire = |observations| {
            encode(&Value::Array(vec![
                id(11),
                Value::Array(vec![
                    Value::Array(vec![Value::from(1_u8), id(12)]),
                    Value::from(180_u64),
                ]),
                Value::from(24_u64),
                id(13),
                id(14),
                id(15),
                Value::Array(vec![
                    Value::Text("invoke".into()),
                    Value::Array(vec![
                        Value::Text("urn:gts:op".into()),
                        id(16),
                        Value::Array(vec![Value::Bytes(vec![2, 0])]),
                        Value::Array(observations),
                    ]),
                ]),
            ]))
        };
        let original = wire(vec![id(17), id(18)]);
        let mut arguments = Arguments::default();
        let request = decode(&original, &mut arguments, &mut meter).unwrap();
        let name = request.identity(&mut meter).unwrap();
        assert_eq!(name.digest, ValueName::of(&original).digest);
        assert_eq!(meter.charges()[Resource::Hashed], original.len() as u64);
        let reordered = wire(vec![id(18), id(17)]);
        let mut arguments = Arguments::default();
        let retry = decode(&reordered, &mut arguments, &mut meter).unwrap();
        let conflict = retry.identity(&mut meter).unwrap();
        assert_eq!(name.invocation, conflict.invocation);
        assert_ne!(name.digest, conflict.digest);
        for count in [1024, 1025] {
            let bytes = wire(vec![Value::Bytes(Vec::new()); count]);
            let mut arguments = Arguments::default();
            let request = decode(&bytes, &mut arguments, &mut meter);
            if count == 1024 {
                assert_eq!(
                    request.unwrap().identity(&mut meter).unwrap().digest,
                    ValueName::of(&bytes).digest
                );
            } else {
                assert!(matches!(
                    request,
                    Err(Error::Capacity {
                        resource: Resource::Fields,
                        requested: 1025
                    })
                ));
            }
        }
    }
}
